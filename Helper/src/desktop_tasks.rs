//! Running and unread desktop agent tasks for the Windows companion.
//!
//! This ports the macOS desktop card pipeline:
//! - Antigravity unread follows `AntigravityUnreadTracker`; running, waiting,
//!   activity and background tasks follow `antigravityRunningTasks` and
//!   `AntigravityActivityReader`.
//! - Codex unread comes from Codex Desktop's own list for the signed-in
//!   identity; running follows `CodexTurnStateReader`.
//! - `DesktopUnreadTaskMonitor` semantics on top: tasks an app marks read
//!   before the user saw them are held until a visit of `READ_DWELL_MS`, and a
//!   task opened from TokenBar is hidden for `READ_LAG_MS` unless a newer turn
//!   finishes.
//! - `UnreadWidgetPublisher` read history for the "recently read" rows.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use chrono::{Local, TimeZone, Timelike};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const QUIET_LIMIT_MS: i64 = 30 * 60 * 1000;
const AGY_BG_COMPLETION_HOLD_MS: i64 = 5 * 60 * 1000;
const STATUS_CHECK_WINDOW_MS: i64 = 6 * 60 * 60 * 1000;
const NO_ANNOTATION_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const OPEN_SWITCH_LAG_MS: i64 = 10_000;
const CODEX_RECENT_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
const READ_DWELL_MS: i64 = 3_000;
const READ_LAG_MS: i64 = 60_000;
const VISIT_HISTORY_MS: i64 = 4 * 60 * 60 * 1000;
const HOLD_LIMIT_MS: i64 = 24 * 60 * 60 * 1000;
const FINISH_GRACE_MS: i64 = 3_000;
const RECENT_LIMIT: usize = 2;
const READ_HISTORY_LIMIT: usize = 10;
const MAX_SCAN_BYTES: u64 = 32 * 1024 * 1024;
const MAX_TEXT_CHARS: usize = 160;

const PLATFORMS: [&str; 3] = ["antigravity", "codex", "claude"];
const CLAUDE_STORE_COMMIT_MARGIN_MS: i64 = 2_000;
const CLAUDE_OVERRIDE_LIFETIME_MS: i64 = 600_000;
const LEVELDB_TABLE_MAGIC: u64 = 0xDB47_7524_8B80_FB57;
const LEVELDB_LOG_BLOCK_SIZE: usize = 32_768;
const LEVELDB_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const CLAUDE_LOG_TAIL_BYTES: u64 = 256 * 1024;
const SQLITE_RECENT_WRITE_GUARD_MS: i64 = 2_000;
const AGY_SMALL_ROOT_SET_LIMIT: usize = 32;
const AGY_HOT_PBTXT_BG_WINDOW_MS: i64 = 15 * 60 * 1000;
const AGY_COLD_PBTXT_BATCH_BG: usize = 8;
const AGY_COLD_PBTXT_BATCH_FG: usize = 32;
const AGY_HOT_CONV_DB_WINDOW_MS: i64 = 10 * 60 * 1000;
const AGY_COLD_CONV_DB_BATCH: usize = 1;
const AGY_COLD_STRIDE_BG: u64 = 4;
const AGY_CONV_DB_CACHE_MAX: usize = 256;
const CODEX_SMALL_THREAD_SET_LIMIT: usize = 8;
const CODEX_HOT_ROLLOUT_WINDOW_MS: i64 = 10 * 60 * 1000;
const CODEX_COLD_ROLLOUT_STRIDE: u64 = 4;
const CODEX_DIR_AND_AUTH_TTL_MS: i64 = 15_000;
const CLAUDE_SUPPORT_DIRS_TTL_MS: i64 = 60_000;
const EXTERNAL_BG_DIR_TTL_MS: i64 = 15_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopUnreadTask {
    pub id: String,
    pub platform: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    pub completed_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_user_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reply_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopPinnedAssistant {
    pub id: String,
    pub platform: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    pub is_running: bool,
    pub is_background: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_step: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopAssistantTask {
    pub id: String,
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_session_title: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    pub started_at_ms: i64,
}

fn default_blocks_completion() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopRunningTask {
    pub id: String,
    pub platform: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_step: Option<String>,
    pub is_background: bool,
    #[serde(default = "default_blocks_completion", skip_serializing)]
    pub blocks_completion: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopRecentTask {
    pub id: String,
    pub platform: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    pub read_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopCacheExpiryAlert {
    pub id: String,
    pub platform: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    pub prompt_tokens: i64,
    pub idle_minutes: i64,
    pub approx_remaining_minutes: i64,
    pub last_turn_ms: i64,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopPlatformCounts {
    pub running: usize,
    pub background: usize,
    pub unread: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopTaskSnapshot {
    pub generated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<DesktopPinnedAssistant>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assistant_tasks: Vec<DesktopAssistantTask>,
    pub running: Vec<DesktopRunningTask>,
    pub background: Vec<DesktopRunningTask>,
    pub unread: Vec<DesktopUnreadTask>,
    pub recent: Vec<DesktopRecentTask>,
    pub by_platform: BTreeMap<String, DesktopPlatformCounts>,
}

fn task_key(platform: &str, id: &str) -> String {
    format!("{platform}/{id}")
}

// ---------------------------------------------------------------------------
// Antigravity unread tracker (port of the macOS AntigravityUnreadTracker)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct AgySession {
    id: String,
    parent_conversation_id: Option<String>,
    title: Option<String>,
    preview: Option<String>,
    workspace_path: Option<String>,
    last_modified_ms: Option<i64>,
    last_modified_s: i64,
    last_user_input_ms: Option<i64>,
    last_user_input_step_index: Option<i64>,
    last_user_view_ms: Option<i64>,
    last_user_view_s: Option<i64>,
    annotation_modified_ms: Option<i64>,
    has_annotation: bool,
    marked_as_unread: bool,
    archived: bool,
    killed: bool,
    active_status: bool,
    not_fully_idle: bool,
    has_active_delegation: bool,
    delegation_activity: Option<String>,
    delegation_started_ms: Option<i64>,
}

#[derive(Debug, Clone, Default)]
struct AgySubagentMeta {
    type_name: Option<String>,
    role: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct AgySwarmMember {
    conversation_id: String,
    role: String,
    last_read_seq: i64,
    last_nudged_seq: i64,
    killed: bool,
}

#[derive(Debug, Clone, Default)]
struct AgySwarmManifest {
    members: BTreeMap<String, AgySwarmMember>,
}

impl AgySession {
    /// Latest moment the user looked at (and optionally typed into) the conversation.
    fn focus_ms(&self, including_input: bool) -> i64 {
        let view = self.last_user_view_ms.unwrap_or(0);
        if including_input {
            view.max(self.last_user_input_ms.unwrap_or(0))
        } else {
            view
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct AgyProgress {
    last_modified_seconds: i64,
    is_working: bool,
    last_focus_millis: Option<i64>,
}

/// The conversation Antigravity's window started showing, or `None` for anything else.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct FocusChange {
    session_id: Option<String>,
    at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct AgyTrackerState {
    progress: BTreeMap<String, AgyProgress>,
    viewed_seconds: BTreeMap<String, i64>,
    /// `last_user_view_time` values written while the user did not actually view the conversation.
    unseen_view_millis: BTreeMap<String, i64>,
    waiting_unread_ids: std::collections::BTreeSet<String>,
    shown_session_id: Option<String>,
    focus_changes: Vec<FocusChange>,
}

#[derive(Debug, Clone)]
struct PendingOpen {
    id: String,
    at_ms: i64,
    baseline_view_ms: i64,
    switched_at_ms: Option<i64>,
}

#[derive(Debug, Default)]
struct AgyTracker {
    state: AgyTrackerState,
    dirty: bool,
    has_baseline: bool,
    pending_open: Option<PendingOpen>,
    waiting: HashSet<String>,
    last_active_running: HashSet<String>,
    last_unread_ids: HashSet<String>,
    unread_cache_valid: bool,
    next_no_annotation_expiry_ms: Option<i64>,
    sessions: Arc<HashMap<String, AgySession>>,
}

impl AgyTracker {
    fn restore(state: Option<AgyTrackerState>) -> Self {
        Self {
            has_baseline: state.is_some(),
            state: state.unwrap_or_default(),
            ..Self::default()
        }
    }

    fn previous_focus(&self, id: &str) -> i64 {
        self.state
            .progress
            .get(id)
            .and_then(|p| p.last_focus_millis)
            .or_else(|| self.sessions.get(id).map(|s| s.focus_ms(true)))
            .unwrap_or(0)
    }

    fn effective_annotation_view_s(session: &AgySession, unseen: Option<i64>) -> i64 {
        if let Some(unseen) = unseen {
            if session.focus_ms(false) <= unseen {
                return 0;
            }
        }
        session.last_user_view_s.unwrap_or(0)
    }

    fn initial_shown(sessions: &HashMap<String, AgySession>) -> Option<(String, i64)> {
        sessions
            .values()
            .filter(|s| !s.archived && s.parent_conversation_id.is_none() && s.focus_ms(true) > 0)
            .max_by_key(|s| {
                (
                    s.focus_ms(true),
                    s.last_user_input_ms.unwrap_or(0),
                    s.annotation_modified_ms.unwrap_or(0),
                )
            })
            .map(|s| (s.id.clone(), s.focus_ms(true)))
    }

    fn record_focus_change(&mut self, id: &str, at_ms: i64, now_ms: i64, force: bool) {
        let changed = self.state.shown_session_id.as_deref() != Some(id);
        let newer_than_last = self
            .state
            .focus_changes
            .last()
            .is_none_or(|c| c.session_id.as_deref() != Some(id) || at_ms > c.at_ms);
        if changed {
            self.state.shown_session_id = Some(id.to_string());
            self.dirty = true;
            self.unread_cache_valid = false;
        }
        if !(changed || force || newer_than_last || self.state.focus_changes.is_empty()) {
            return;
        }
        self.state.focus_changes.retain(|c| now_ms - c.at_ms < VISIT_HISTORY_MS);
        self.state.focus_changes.push(FocusChange {
            session_id: Some(id.to_string()),
            at_ms,
        });
        self.dirty = true;
    }

    fn is_explicitly_read(&self, id: &str) -> bool {
        let Some(session) = self.sessions.get(id).filter(|s| !s.archived) else {
            return false;
        };
        if session.marked_as_unread || self.state.waiting_unread_ids.contains(id) {
            return false;
        }
        let annotation_s = Self::effective_annotation_view_s(
            session,
            self.state.unseen_view_millis.get(id).copied(),
        );
        annotation_s > 0 && annotation_s >= session.last_modified_s
    }

    #[cfg(test)]
    fn update(
        &mut self,
        sessions: &HashMap<String, AgySession>,
        active_running: &HashSet<String>,
        waiting: &HashSet<String>,
        antigravity_active: bool,
        now_ms: i64,
    ) -> HashSet<String> {
        let shared = Arc::new(sessions.clone());
        self.update_shared(&shared, active_running, waiting, antigravity_active, now_ms)
    }

    fn update_shared(
        &mut self,
        sessions: &Arc<HashMap<String, AgySession>>,
        active_running: &HashSet<String>,
        waiting: &HashSet<String>,
        antigravity_active: bool,
        now_ms: i64,
    ) -> HashSet<String> {
        let same_sessions = self.has_baseline && Arc::ptr_eq(&self.sessions, sessions);
        let same_running = self.has_baseline && self.last_active_running == *active_running;
        let same_waiting = self.has_baseline && self.waiting == *waiting;

        if same_sessions
            && same_running
            && same_waiting
            && self.pending_open.is_none()
            && !antigravity_active
            && self.unread_cache_valid
            && self
                .next_no_annotation_expiry_ms
                .is_none_or(|expiry| now_ms < expiry)
        {
            if self
                .state
                .focus_changes
                .iter()
                .any(|c| now_ms - c.at_ms >= VISIT_HISTORY_MS)
            {
                let before = self.state.focus_changes.len();
                self.state
                    .focus_changes
                    .retain(|c| now_ms - c.at_ms < VISIT_HISTORY_MS);
                if self.state.focus_changes.len() != before {
                    self.dirty = true;
                }
            }
            return self.last_unread_ids.clone();
        }

        if let Some(pending) = self.pending_open.as_mut() {
            if now_ms - pending.at_ms >= OPEN_SWITCH_LAG_MS {
                self.pending_open = None;
            } else if pending.switched_at_ms.is_none() {
                if let Some(target) = sessions.get(&pending.id) {
                    let view = target.focus_ms(false);
                    if view > pending.baseline_view_ms {
                        pending.switched_at_ms = Some(view);
                    }
                }
            }
        }
        let pending = self.pending_open.clone();
        let is_open_switch_side_effect = |id: &str, view_ms: i64| -> bool {
            match &pending {
                Some(p) if p.id != id && now_ms - p.at_ms < OPEN_SWITCH_LAG_MS => match p.switched_at_ms {
                    Some(switched) => view_ms <= switched + 100,
                    None => view_ms <= p.at_ms + 3_000,
                },
                _ => false,
            }
        };

        if !self.has_baseline {
            if self.state.shown_session_id.is_none() {
                if let Some((id, at)) = Self::initial_shown(sessions) {
                    self.state.shown_session_id = Some(id.clone());
                    self.dirty = true;
                    if self.state.focus_changes.is_empty() {
                        self.state.focus_changes.push(FocusChange { session_id: Some(id), at_ms: at });
                    }
                }
            }
        } else if !same_sessions {
            let progress = &self.state.progress;
            let did_advance_in_background = |target_id: &str| -> bool {
                if antigravity_active {
                    return false;
                }
                let Some(target) = sessions.get(target_id) else {
                    return false;
                };
                let target_working = active_running.contains(target_id);
                progress.get(target_id).is_some_and(|p| {
                    target.last_modified_s > p.last_modified_seconds
                        || (p.is_working && !target_working)
                })
            };
            for (id, session) in sessions.iter().filter(|(_, s)| !s.archived) {
                let previous_focus = self
                    .state
                    .progress
                    .get(id)
                    .and_then(|p| p.last_focus_millis)
                    .or_else(|| self.sessions.get(id).map(|s| s.focus_ms(true)))
                    .unwrap_or(0);
                let previous_annotation_s = match self.state.unseen_view_millis.get(id) {
                    Some(&unseen) if previous_focus <= unseen => 0,
                    _ => previous_focus / 1000,
                };
                let previous_viewed =
                    previous_annotation_s.max(self.state.viewed_seconds.get(id).copied().unwrap_or(0));
                let had_unread_turn =
                    session.marked_as_unread || session.last_modified_s > previous_viewed;
                let current_view = session.focus_ms(false);
                if current_view > previous_focus {
                    let is_working = active_running.contains(id);
                    let advanced_in_background = did_advance_in_background(id)
                        || session
                            .parent_conversation_id
                            .as_deref()
                            .is_some_and(did_advance_in_background);
                    let switch_check_id = session.parent_conversation_id.as_deref().unwrap_or(id);
                    if is_open_switch_side_effect(switch_check_id, current_view) || advanced_in_background {
                        if had_unread_turn {
                            let entry = self.state.unseen_view_millis.entry(id.clone()).or_insert(0);
                            let next_val = (*entry).max(current_view);
                            if next_val != *entry {
                                *entry = next_val;
                                self.dirty = true;
                            }
                        }
                    } else {
                        if self.state.unseen_view_millis.remove(id).is_some() {
                            self.dirty = true;
                        }
                        if !session.marked_as_unread && self.state.waiting_unread_ids.remove(id) {
                            self.dirty = true;
                        }
                        if !is_working && session.last_modified_s > 0 {
                            let prev = self.state.viewed_seconds.get(id).copied();
                            let next_val = prev.unwrap_or(0).max(session.last_modified_s);
                            if prev != Some(next_val) {
                                self.state.viewed_seconds.insert(id.clone(), next_val);
                                self.dirty = true;
                            }
                        }
                    }
                }
            }

            let current_shown = self.state.shown_session_id.clone();
            let pending_id = pending.as_ref().map(|p| p.id.clone());
            let mut advanced: Vec<((bool, i64, bool, i64), String, i64)> = sessions
                .values()
                .filter(|s| !s.archived && s.parent_conversation_id.is_none())
                .filter_map(|s| {
                    let millis = s.focus_ms(antigravity_active);
                    if millis == 0 {
                        return None;
                    }
                    let previous = self.previous_focus(&s.id);
                    if millis <= previous
                        || is_open_switch_side_effect(&s.id, millis)
                        || self.state.unseen_view_millis.get(&s.id).is_some_and(|&u| millis <= u)
                    {
                        return None;
                    }
                    let is_pending = pending_id.as_deref() == Some(s.id.as_str());
                    let is_switch = current_shown.as_deref() != Some(s.id.as_str());
                    Some(((is_pending, millis, is_switch, -previous), s.id.clone(), millis))
                })
                .collect();
            advanced.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, id, millis) in advanced {
                self.record_focus_change(&id, millis, now_ms, false);
            }
        }

        let active_shown = if antigravity_active {
            self.state
                .shown_session_id
                .clone()
                .or_else(|| Self::initial_shown(sessions).map(|(id, _)| id))
        } else {
            None
        };
        let is_shown_in_foreground = |session: &AgySession| -> bool {
            let Some(shown_id) = active_shown.as_deref() else {
                return false;
            };
            session.id == shown_id || session.parent_conversation_id.as_deref() == Some(shown_id)
        };
        if !same_waiting {
            for id in waiting.difference(&self.waiting) {
                if sessions.get(id).is_some_and(|s| !is_shown_in_foreground(s))
                    && self.state.waiting_unread_ids.insert(id.clone())
                {
                    self.dirty = true;
                }
            }
        }
        if !self.state.waiting_unread_ids.is_empty() {
            let before = self.state.waiting_unread_ids.len();
            let AgyTrackerState {
                waiting_unread_ids,
                unseen_view_millis,
                viewed_seconds,
                ..
            } = &mut self.state;
            waiting_unread_ids.retain(|id| {
                let Some(session) = sessions.get(id) else {
                    return false;
                };
                if !waiting.contains(id) || is_shown_in_foreground(session) {
                    return false;
                }
                if session.marked_as_unread {
                    return true;
                }
                let annotation_s = Self::effective_annotation_view_s(
                    session,
                    unseen_view_millis.get(id).copied(),
                );
                let viewed = annotation_s.max(viewed_seconds.get(id).copied().unwrap_or(0));
                viewed < session.last_modified_s
            });
            if self.state.waiting_unread_ids.len() != before {
                self.dirty = true;
            }
        }

        if self.has_baseline && antigravity_active && active_shown.is_some() {
            for (id, session) in sessions.iter().filter(|(_, s)| !s.archived) {
                if is_shown_in_foreground(session)
                    && !active_running.contains(id)
                    && session.last_modified_s > 0
                {
                    let prev = self.state.viewed_seconds.get(id).copied();
                    let next_val = prev.unwrap_or(0).max(session.last_modified_s);
                    if prev != Some(next_val) {
                        self.state.viewed_seconds.insert(id.clone(), next_val);
                        self.dirty = true;
                    }
                    if self.state.unseen_view_millis.remove(id).is_some() {
                        self.dirty = true;
                    }
                }
            }
        }

        if !same_sessions {
            self.sessions = Arc::clone(sessions);
        }
        if !same_waiting {
            self.waiting = waiting.clone();
        }
        if !(same_sessions && same_running) {
            if !same_running {
                self.last_active_running = active_running.clone();
            }
            if !same_sessions {
                let before = self.state.progress.len();
                self.state.progress.retain(|id, _| sessions.contains_key(id));
                if self.state.progress.len() != before {
                    self.dirty = true;
                }
            }
            for (id, s) in sessions.iter() {
                let next_prog = AgyProgress {
                    last_modified_seconds: s.last_modified_s,
                    is_working: active_running.contains(id),
                    last_focus_millis: Some(s.focus_ms(true)),
                };
                match self.state.progress.get_mut(id) {
                    Some(existing) if *existing == next_prog => {}
                    Some(existing) => {
                        *existing = next_prog;
                        self.dirty = true;
                    }
                    None => {
                        self.state.progress.insert(id.clone(), next_prog);
                        self.dirty = true;
                    }
                }
            }
        }

        if !self.state.unseen_view_millis.is_empty() {
            let before = self.state.unseen_view_millis.len();
            let AgyTrackerState {
                unseen_view_millis,
                viewed_seconds,
                ..
            } = &mut self.state;
            unseen_view_millis.retain(|id, unseen| {
                let Some(session) = sessions.get(id).filter(|s| !s.archived) else {
                    return false;
                };
                let view = session.focus_ms(false);
                view > 0
                    && view <= *unseen
                    && viewed_seconds.get(id).copied().unwrap_or(0) < session.last_modified_s
            });
            if self.state.unseen_view_millis.len() != before {
                self.dirty = true;
            }
        }
        if !self.state.viewed_seconds.is_empty() {
            let before = self.state.viewed_seconds.len();
            let AgyTrackerState {
                unseen_view_millis,
                viewed_seconds,
                ..
            } = &mut self.state;
            viewed_seconds.retain(|id, viewed| {
                let Some(session) = sessions.get(id).filter(|s| !s.archived) else {
                    return false;
                };
                Self::effective_annotation_view_s(session, unseen_view_millis.get(id).copied()) < *viewed
            });
            if self.state.viewed_seconds.len() != before {
                self.dirty = true;
            }
        }
        if !self.state.focus_changes.is_empty() {
            let before = self.state.focus_changes.len();
            self.state.focus_changes.retain(|c| now_ms - c.at_ms < VISIT_HISTORY_MS);
            if self.state.focus_changes.len() != before {
                self.dirty = true;
            }
        }
        self.has_baseline = true;

        let mut next_no_annotation_expiry: Option<i64> = None;
        let unread_ids: HashSet<String> = sessions
            .iter()
            .filter(|(_, s)| !s.archived)
            .filter_map(|(id, session)| {
                if waiting.contains(id) || self.state.waiting_unread_ids.contains(id) {
                    return Some(id.clone());
                }
                if active_running.contains(id) {
                    return None;
                }
                if session.marked_as_unread {
                    return Some(id.clone());
                }
                if !session.has_annotation {
                    let recent = session
                        .last_modified_ms
                        .is_some_and(|m| now_ms - m < NO_ANNOTATION_WINDOW_MS);
                    if !recent {
                        return None;
                    }
                    if let Some(m) = session.last_modified_ms {
                        let exp = m.saturating_add(NO_ANNOTATION_WINDOW_MS);
                        next_no_annotation_expiry =
                            Some(next_no_annotation_expiry.map_or(exp, |cur| cur.min(exp)));
                    }
                }
                let annotation_s = Self::effective_annotation_view_s(
                    session,
                    self.state.unseen_view_millis.get(id).copied(),
                );
                let viewed = annotation_s.max(self.state.viewed_seconds.get(id).copied().unwrap_or(0));
                (session.last_modified_s > viewed).then(|| id.clone())
            })
            .collect();
        self.last_unread_ids = unread_ids.clone();
        self.next_no_annotation_expiry_ms = next_no_annotation_expiry;
        self.unread_cache_valid = true;
        unread_ids
    }

    /// The user opened (or dismissed) the conversation from TokenBar.
    fn mark_viewed(&mut self, id: &str, effective_ms: i64, now_ms: i64, open_switch: bool) {
        let modified = self.sessions.get(id).map_or(0, |s| s.last_modified_s);
        let target = modified.max(effective_ms.div_euclid(1000));
        let prev = self.state.viewed_seconds.get(id).copied();
        let next_val = prev.unwrap_or(0).max(target);
        if prev != Some(next_val) {
            self.state.viewed_seconds.insert(id.to_string(), next_val);
            self.dirty = true;
        }
        if self.state.unseen_view_millis.remove(id).is_some() {
            self.dirty = true;
        }
        if self.state.waiting_unread_ids.remove(id) {
            self.dirty = true;
        }
        self.unread_cache_valid = false;
        if open_switch {
            let focus_id = self
                .sessions
                .get(id)
                .and_then(|s| s.parent_conversation_id.clone())
                .unwrap_or_else(|| id.to_string());
            let baseline = self.sessions.get(&focus_id).map_or(0, |s| s.focus_ms(false));
            self.pending_open = Some(PendingOpen {
                id: focus_id.clone(),
                at_ms: now_ms,
                baseline_view_ms: baseline,
                switched_at_ms: None,
            });
            self.record_focus_change(&focus_id, now_ms, now_ms, true);
        }
    }
}

// ---------------------------------------------------------------------------
// Claude Desktop unread tracker (port of the macOS ClaudeUnreadTracker)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct ClaudeSession {
    id: String,
    completed_turns: i64,
    last_focused_at: i64,
    archived: bool,
    modified_ms: i64,
    title: Option<String>,
    workspace_path: Option<String>,
    cli_session_id: Option<String>,
    last_activity_ms: Option<i64>,
    last_turn_edge_ms: Option<i64>,
    starting_since_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ClaudeProgress {
    completed_turns: i64,
    last_focused_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ClaudeOverride {
    is_unread: bool,
    since_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recorded_turns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until_seen: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ClaudeTrackerState {
    progress: BTreeMap<String, ClaudeProgress>,
    overrides: BTreeMap<String, ClaudeOverride>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClaudeShownSession {
    Unknown,
    None,
    Session(String),
}

#[derive(Debug, Default)]
struct ClaudeTracker {
    state: ClaudeTrackerState,
    dirty: bool,
    has_baseline: bool,
    waiting: HashSet<String>,
    sessions: HashMap<String, ClaudeSession>,
    session_cache: HashMap<PathBuf, (FileStamp, ClaudeSession)>,
}

impl ClaudeTracker {
    fn restore(state: Option<ClaudeTrackerState>) -> Self {
        Self {
            has_baseline: state.is_some(),
            state: state.unwrap_or_default(),
            ..Self::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update<F>(
        &mut self,
        store: &HashSet<String>,
        store_committed_at_ms: i64,
        sessions: &HashMap<String, ClaudeSession>,
        finished_turns: &HashSet<String>,
        waiting: &HashSet<String>,
        is_claude_active: bool,
        mut shown_session: F,
        now_ms: i64,
    ) -> HashSet<String>
    where
        F: FnMut() -> ClaudeShownSession,
    {
        if self.has_baseline {
            let mut all_finished = finished_turns.clone();
            all_finished.extend(waiting.difference(&self.waiting).cloned());
            self.record_events(sessions, &all_finished, is_claude_active, &mut shown_session, now_ms);
        }

        if is_claude_active && self.state.overrides.values().any(|o| o.until_seen == Some(true)) {
            if let ClaudeShownSession::Session(id) = shown_session() {
                if self.state.overrides.get(&id).is_some_and(|o| o.until_seen == Some(true)) {
                    self.state.overrides.insert(
                        id,
                        ClaudeOverride {
                            is_unread: false,
                            since_ms: now_ms,
                            recorded_turns: None,
                            until_seen: None,
                        },
                    );
                    self.dirty = true;
                }
            }
        }

        self.sessions = sessions.clone();
        let before_prog = self.state.progress.len();
        self.state.progress.retain(|id, _| sessions.contains_key(id));
        if self.state.progress.len() != before_prog {
            self.dirty = true;
        }
        for (id, s) in sessions {
            let next_prog = ClaudeProgress {
                completed_turns: s.completed_turns,
                last_focused_at: s.last_focused_at,
            };
            match self.state.progress.get_mut(id) {
                Some(existing) if *existing == next_prog => {}
                Some(existing) => {
                    *existing = next_prog;
                    self.dirty = true;
                }
                None => {
                    self.state.progress.insert(id.clone(), next_prog);
                    self.dirty = true;
                }
            }
        }
        self.has_baseline = true;
        if self.waiting != *waiting {
            self.waiting = waiting.clone();
        }

        if !self.state.overrides.is_empty() {
            let before = self.state.overrides.len();
            self.state.overrides.retain(|id, o| {
                if o.until_seen == Some(true) {
                    return sessions.contains_key(id);
                }
                if o.is_unread == store.contains(id) {
                    return false;
                }
                if waiting.contains(id) {
                    return true;
                }
                if now_ms >= o.since_ms + CLAUDE_OVERRIDE_LIFETIME_MS {
                    return false;
                }
                if let Some(recorded) = o.recorded_turns {
                    if sessions.get(id).map_or(i64::MAX, |s| s.completed_turns) <= recorded {
                        return true;
                    }
                }
                store_committed_at_ms <= o.since_ms + CLAUDE_STORE_COMMIT_MARGIN_MS
            });
            if self.state.overrides.len() != before {
                self.dirty = true;
            }
        }

        store
            .iter()
            .chain(self.state.overrides.keys())
            .filter(|id| sessions.get(*id).is_some_and(|s| !s.archived))
            .filter(|id| self.state.overrides.get(*id).map_or_else(|| store.contains(*id), |o| o.is_unread))
            .cloned()
            .collect()
    }

    fn record_events<F>(
        &mut self,
        sessions: &HashMap<String, ClaudeSession>,
        finished_turns: &HashSet<String>,
        is_claude_active: bool,
        shown_session: &mut F,
        now_ms: i64,
    ) where
        F: FnMut() -> ClaudeShownSession,
    {
        let completed_turn = sessions.iter().any(|(id, s)| {
            self.state
                .progress
                .get(id)
                .is_some_and(|prev| s.completed_turns > prev.completed_turns)
        });
        let shown_id = if completed_turn || !finished_turns.is_empty() {
            match shown_session() {
                ClaudeShownSession::Session(id) => Some(id),
                ClaudeShownSession::None => None,
                ClaudeShownSession::Unknown => sessions
                    .values()
                    .filter(|s| !s.archived)
                    .max_by_key(|s| s.last_focused_at)
                    .map(|s| s.id.clone()),
            }
        } else {
            None
        };

        for (id, session) in sessions {
            let Some(previous) = self.state.progress.get(id) else {
                continue;
            };
            if session.last_focused_at > previous.last_focused_at {
                let next_ov = ClaudeOverride {
                    is_unread: false,
                    since_ms: session.last_focused_at,
                    recorded_turns: None,
                    until_seen: None,
                };
                if self.state.overrides.get(id) != Some(&next_ov) {
                    self.state.overrides.insert(id.clone(), next_ov);
                    self.dirty = true;
                }
            }
            let is_unseen = shown_id.as_deref() == Some(id.as_str()) && !is_claude_active;
            if session.completed_turns > previous.completed_turns {
                let next_ov = ClaudeOverride {
                    is_unread: shown_id.as_deref() != Some(id.as_str()) || is_unseen,
                    since_ms: session.modified_ms,
                    recorded_turns: None,
                    until_seen: is_unseen.then_some(true),
                };
                if self.state.overrides.get(id) != Some(&next_ov) {
                    self.state.overrides.insert(id.clone(), next_ov);
                    self.dirty = true;
                }
            } else if finished_turns.contains(id) {
                let next_ov = ClaudeOverride {
                    is_unread: shown_id.as_deref() != Some(id.as_str()) || is_unseen,
                    since_ms: now_ms,
                    recorded_turns: Some(session.completed_turns),
                    until_seen: is_unseen.then_some(true),
                };
                if self.state.overrides.get(id) != Some(&next_ov) {
                    self.state.overrides.insert(id.clone(), next_ov);
                    self.dirty = true;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Hold / read-lag layer (port of the macOS DesktopUnreadTaskMonitor)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct Visit {
    start_ms: i64,
    end_ms: Option<i64>,
}

#[derive(Debug, Clone)]
struct HeldTask {
    task: DesktopUnreadTask,
    since_ms: i64,
}

// ---------------------------------------------------------------------------
// Monitor
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PersistedState {
    antigravity: Option<AgyTrackerState>,
    claude: Option<ClaudeTrackerState>,
    /// Tasks dismissed in TokenBar ("全部已读" / ×), keyed by `platform/id`, with the
    /// completion time they were dismissed at. A newer turn shows the task again.
    dismissed: BTreeMap<String, i64>,
    read_history: Vec<DesktopRecentTask>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    agy_cache_notified: BTreeMap<String, i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedStateRef<'a> {
    antigravity: Option<&'a AgyTrackerState>,
    claude: Option<&'a ClaudeTrackerState>,
    dismissed: &'a BTreeMap<String, i64>,
    read_history: &'a [DesktopRecentTask],
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    agy_cache_notified: &'a BTreeMap<String, i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    modified_ms: i64,
    modified_ns: u32,
    len: u64,
}

#[derive(Debug, Clone, Default)]
struct PbtxtAnnotation {
    title: Option<String>,
    last_user_view_ms: Option<i64>,
    last_user_view_s: Option<i64>,
    marked_as_unread: bool,
    archived: bool,
    side_question_cascade_ids: Vec<String>,
    side_question_titles: HashMap<String, String>,
}

#[derive(Debug, Clone)]
struct CodexThread {
    id: String,
    title: Option<String>,
    cwd: Option<String>,
    rollout_path: Option<String>,
    updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgyDbRow {
    id: String,
    title: Option<String>,
    preview: Option<String>,
    step_count: i64,
    last_modified_ms: Option<i64>,
    last_user_input_ms: Option<i64>,
    last_user_input_step_index: Option<i64>,
    workspace_path: Option<String>,
    active_status: bool,
    agent_name: Option<String>,
    parent_id: Option<String>,
    nesting_depth: i64,
    not_fully_idle: bool,
    killed: bool,
}

#[derive(Debug)]
struct AgyDbSnapshot {
    archived_ids: HashSet<String>,
    extra_parents: HashMap<String, String>,
    raws: BTreeMap<String, AgyDbRow>,
    root_ids: Vec<String>,
    eligible_root_ids: Vec<String>,
    active_raw_ids: Vec<String>,
}

#[derive(Debug, Clone)]
struct AgyDbCache {
    db_path: PathBuf,
    db_stamp: FileStamp,
    wal_stamp: Option<FileStamp>,
    change_counter: Option<u32>,
    wal_sig: Option<[u8; 48]>,
    needs_post_tick_verify: bool,
    generation: u64,
    snapshot: Arc<AgyDbSnapshot>,
}

#[derive(Debug, Clone)]
struct AgyConvDbEntry {
    db_stamp: FileStamp,
    wal_stamp: Option<FileStamp>,
    change_counter: Option<u32>,
    wal_sig: Option<[u8; 48]>,
    needs_post_tick_verify: bool,
    latest_mtime_ms: Option<i64>,
    last_step_status: Option<i64>,
    running_steps: BTreeMap<i64, Option<i64>>,
}

#[derive(Debug, Clone)]
enum AgyConvDbSlot {
    Missing,
    Present(AgyConvDbEntry),
}

#[derive(Debug, Clone)]
struct CachedSideBase {
    id: String,
    parent_id: String,
    title: String,
    workspace_path: Option<String>,
    last_modified_ms: Option<i64>,
    last_user_input_ms: Option<i64>,
    last_user_input_step_index: Option<i64>,
    killed: bool,
    active_status: bool,
    not_fully_idle: bool,
    transcript_path: PathBuf,
    transcript_stamp: Option<FileStamp>,
    side_pbtxt_stamp: Option<FileStamp>,
    step_summary: Option<(bool, Option<i64>, Option<i64>)>,
}

#[derive(Debug, Default)]
struct AgySessionCache {
    root: PathBuf,
    db_generation: u64,
    initialized: bool,
    annotations_dir_stamp: Option<FileStamp>,
    root_annotations: HashMap<String, (Option<Arc<PbtxtAnnotation>>, Option<FileStamp>)>,
    pbtxt_side_parents: HashMap<String, String>,
    root_swarms: HashMap<String, (FileStamp, Arc<AgySwarmManifest>)>,
    /// `None` caches skipped/archived/empty side candidates to avoid repeated `stat()` storms.
    side_sessions: HashMap<String, Option<CachedSideBase>>,
    child_created_ms: HashMap<String, Option<i64>>,
    cold_pbtxt_cursor: usize,
    cold_swarm_cursor: usize,
    cold_swarm_tick: u64,
    cold_side_cursor: usize,
    cold_side_tick: u64,
    sessions: Arc<HashMap<String, AgySession>>,
    sessions_generation: u64,
    next_quiet_expiry_ms: Option<i64>,
    delegating_ids: HashSet<String>,
}

#[derive(Debug, Clone)]
struct ExternalBgTaskRecord {
    platform: String,
    thread_id: String,
    task_id: String,
    created_ms: i64,
    started_ms: i64,
    activity: String,
}

#[derive(Debug, Clone)]
struct CodexDbCache {
    db_path: PathBuf,
    db_stamp: FileStamp,
    wal_stamp: Option<FileStamp>,
    change_counter: Option<u32>,
    wal_sig: Option<[u8; 48]>,
    needs_post_tick_verify: bool,
    legacy_unread_gen: u64,
    unread_ids: Arc<HashSet<String>>,
    threads: Arc<Vec<CodexThread>>,
}

#[derive(Debug, Clone)]
struct ClaudeLevelDbCache {
    dir: PathBuf,
    stamp: BTreeMap<PathBuf, FileStamp>,
    unread_ids: Arc<HashSet<String>>,
    committed_at_ms: i64,
}

#[derive(Debug, Clone, Default)]
struct AppState {
    running: bool,
    launched_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct AssistantGateMeta {
    enabled: bool,
    provider: Option<String>,
    session_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct AssistantGateEntry {
    platform: String,
    session_id: String,
    status: String,
    activity: Option<String>,
    turn_completed_at_ms: Option<i64>,
    updated_at_ms: i64,
    expires_at_ms: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct AssistantGateSnapshot {
    assistant: AssistantGateMeta,
    gates: HashMap<String, AssistantGateEntry>,
}

fn default_assistant_gate_path() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os("TOKENBAR_ASSISTANT_GATE_PATH").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(override_path));
    }
    #[cfg(target_os = "macos")]
    {
        return std::env::var_os("HOME").map(|h| {
            PathBuf::from(h).join("Library/Application Support/TokenBar/assistant-gate.json")
        });
    }
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(local).join("TokenBar").join("assistant-gate.json"));
        }
        return std::env::var_os("USERPROFILE").map(|h| {
            PathBuf::from(h).join("AppData").join("Local").join("TokenBar").join("assistant-gate.json")
        });
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg).join("TokenBar/assistant-gate.json"));
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/TokenBar/assistant-gate.json"))
    }
}

pub struct DesktopTaskMonitor {
    state_path: Option<PathBuf>,
    assistant_gate_path_override: Option<PathBuf>,
    assistant_gate_cache: Option<(PathBuf, Option<FileStamp>, Arc<AssistantGateSnapshot>)>,
    agy: AgyTracker,
    claude: ClaudeTracker,
    claude_support_dirs_override: Option<Vec<PathBuf>>,
    claude_support_dirs_cache: Option<(i64, Vec<PathBuf>)>,
    dismissed: BTreeMap<String, i64>,
    read_history: Vec<DesktopRecentTask>,
    last_saved: Vec<u8>,
    persisted_dirty: bool,

    foreground_platform: Option<String>,
    apps: HashMap<String, AppState>,
    visits: HashMap<String, Vec<Visit>>,
    reported: HashMap<String, Vec<DesktopUnreadTask>>,
    held: HashMap<String, HashMap<String, HeldTask>>,
    existing: HashMap<String, Option<Arc<HashSet<String>>>>,
    opened_at: HashMap<String, HashMap<String, i64>>,
    opens: HashMap<String, Vec<(String, i64)>>,
    running_ids: HashMap<String, HashSet<String>>,
    previous: DesktopTaskSnapshot,
    finished_turns: HashMap<String, (DesktopRecentTask, i64)>,

    pbtxt_cache: HashMap<PathBuf, (FileStamp, Arc<PbtxtAnnotation>)>,
    agy_db_cache: Option<AgyDbCache>,
    agy_db_gen: u64,
    agy_session_cache: AgySessionCache,
    agy_conv_db_cache: HashMap<PathBuf, AgyConvDbSlot>,
    agy_cold_conv_db_cursor: usize,
    agy_cold_conv_db_tick: u64,
    agy_last_sessions_gen: u64,
    agy_existing_cache: Option<(u64, Option<String>, Arc<HashSet<String>>)>,
    agy_turns: HashMap<PathBuf, AgyTurnProgress>,
    agy_backgrounds: HashMap<PathBuf, AgyBackgroundProgress>,
    agy_background_ids: HashSet<String>,
    agy_subagent_cache: HashMap<PathBuf, (FileStamp, AgySubagentMeta)>,
    agy_swarm_cache: HashMap<PathBuf, (FileStamp, Arc<AgySwarmManifest>)>,
    agy_assistant_cache: Option<(PathBuf, Option<FileStamp>, Arc<AgyAssistantParsedState>)>,
    external_bg_dir_cache: Option<(PathBuf, i64, Option<PathBuf>)>,
    external_bg_cache: HashMap<PathBuf, (FileStamp, Option<ExternalBgTaskRecord>)>,
    active_agy_assistant_id: Option<String>,
    agy_cache_notified: BTreeMap<String, i64>,
    agy_cache_in_flight: HashMap<String, (i64, i64)>,
    agy_cache_signals: HashMap<PathBuf, (FileStamp, AgyCacheSignals)>,
    last_agy_cache_scan_ms: Option<i64>,
    codex_state_db_cache: Option<(PathBuf, i64, Option<FileStamp>, Option<PathBuf>)>,
    codex_db_cache: Option<CodexDbCache>,
    codex_turns: HashMap<PathBuf, CodexTurnProgress>,
    codex_rollout_stamps: HashMap<PathBuf, Option<FileStamp>>,
    codex_cold_rollout_cursor: usize,
    codex_cold_rollout_tick: u64,
    codex_previews: HashMap<PathBuf, (FileStamp, CodexPreview)>,
    codex_unread_cache: Option<(PathBuf, FileStamp, Option<String>, u64, Arc<HashSet<String>>)>,
    codex_unread_gen: u64,
    codex_activity_ms: HashMap<String, i64>,
    codex_identity_cache: Option<(PathBuf, i64, Option<FileStamp>, Option<String>)>,

    claude_turns: HashMap<PathBuf, (FileStamp, ClaudeTurnStatus)>,
    claude_activities: HashMap<PathBuf, ClaudeActivityProgress>,
    claude_backgrounds: HashMap<PathBuf, ClaudeBackgroundProgress>,
    claude_previews: HashMap<PathBuf, (FileStamp, ClaudePreview)>,
    claude_transcripts: HashMap<String, (String, PathBuf, i64)>,
    claude_waiting_ids: HashSet<String>,
    claude_background_ids: HashSet<String>,
    claude_leveldb_cache: Option<ClaudeLevelDbCache>,
    claude_log_cache: Option<(PathBuf, FileStamp, ClaudeShownSession, Vec<FocusChange>)>,
    enabled_platforms: Option<HashSet<String>>,
}

impl Default for DesktopTaskMonitor {
    fn default() -> Self {
        Self::new(None)
    }
}

impl DesktopTaskMonitor {
    pub fn new(state_path: Option<PathBuf>) -> Self {
        let persisted = state_path
            .as_ref()
            .and_then(|p| fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice::<PersistedState>(&bytes).ok());
        let last_saved = persisted
            .as_ref()
            .and_then(|p| serde_json::to_vec(p).ok())
            .unwrap_or_default();
        let persisted = persisted.unwrap_or_default();
        Self {
            state_path,
            assistant_gate_path_override: None,
            assistant_gate_cache: None,
            agy: AgyTracker::restore(persisted.antigravity),
            claude: ClaudeTracker::restore(persisted.claude),
            claude_support_dirs_override: None,
            claude_support_dirs_cache: None,
            dismissed: persisted.dismissed,
            read_history: persisted.read_history,
            last_saved,
            persisted_dirty: true,
            foreground_platform: None,
            apps: HashMap::new(),
            visits: HashMap::new(),
            reported: HashMap::new(),
            held: HashMap::new(),
            existing: HashMap::new(),
            opened_at: HashMap::new(),
            opens: HashMap::new(),
            running_ids: HashMap::new(),
            previous: DesktopTaskSnapshot::default(),
            finished_turns: HashMap::new(),
            pbtxt_cache: HashMap::new(),
            agy_db_cache: None,
            agy_db_gen: 0,
            agy_session_cache: AgySessionCache::default(),
            agy_conv_db_cache: HashMap::new(),
            agy_cold_conv_db_cursor: 0,
            agy_cold_conv_db_tick: 0,
            agy_last_sessions_gen: 0,
            agy_existing_cache: None,
            agy_turns: HashMap::new(),
            agy_backgrounds: HashMap::new(),
            agy_background_ids: HashSet::new(),
            agy_subagent_cache: HashMap::new(),
            agy_swarm_cache: HashMap::new(),
            agy_assistant_cache: None,
            external_bg_dir_cache: None,
            external_bg_cache: HashMap::new(),
            active_agy_assistant_id: None,
            agy_cache_notified: persisted.agy_cache_notified,
            agy_cache_in_flight: HashMap::new(),
            agy_cache_signals: HashMap::new(),
            last_agy_cache_scan_ms: None,
            codex_state_db_cache: None,
            codex_db_cache: None,
            codex_turns: HashMap::new(),
            codex_rollout_stamps: HashMap::new(),
            codex_cold_rollout_cursor: 0,
            codex_cold_rollout_tick: 0,
            codex_previews: HashMap::new(),
            codex_unread_cache: None,
            codex_unread_gen: 0,
            codex_activity_ms: HashMap::new(),
            codex_identity_cache: None,
            claude_turns: HashMap::new(),
            claude_activities: HashMap::new(),
            claude_backgrounds: HashMap::new(),
            claude_previews: HashMap::new(),
            claude_transcripts: HashMap::new(),
            claude_waiting_ids: HashSet::new(),
            claude_background_ids: HashSet::new(),
            claude_leveldb_cache: None,
            claude_log_cache: None,
            enabled_platforms: None,
        }
    }

    pub fn set_enabled_platforms<I, S>(&mut self, platforms: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let enabled: HashSet<String> = platforms.into_iter().map(Into::into).collect();
        for platform in PLATFORMS {
            if !enabled.contains(platform) {
                self.running_ids.remove(platform);
                self.reported.remove(platform);
                self.held.remove(platform);
                self.existing.remove(platform);
            }
        }
        self.enabled_platforms = Some(enabled);
    }

    fn is_platform_enabled(&self, platform: &str) -> bool {
        self.enabled_platforms
            .as_ref()
            .is_none_or(|enabled| enabled.contains(platform))
    }

    #[cfg(test)]
    fn set_claude_support_dirs(&mut self, dirs: Vec<PathBuf>) {
        self.claude_support_dirs_override = Some(dirs);
    }

    #[cfg(test)]
    fn set_assistant_gate_path(&mut self, path: PathBuf) {
        self.assistant_gate_path_override = Some(path);
        self.assistant_gate_cache = None;
    }

    fn load_assistant_gate(&mut self) -> Arc<AssistantGateSnapshot> {
        let Some(path) = self
            .assistant_gate_path_override
            .clone()
            .or_else(default_assistant_gate_path)
        else {
            return Arc::new(AssistantGateSnapshot::default());
        };
        let stamp = file_stamp(&path);
        if let Some((cached_path, cached_stamp, cached_doc)) = &self.assistant_gate_cache {
            if cached_path == &path && cached_stamp == &stamp {
                return Arc::clone(cached_doc);
            }
        }
        let doc = Arc::new(if stamp.is_some() {
            fs::read(&path)
                .ok()
                .and_then(|b| serde_json::from_slice::<AssistantGateSnapshot>(&b).ok())
                .unwrap_or_default()
        } else {
            AssistantGateSnapshot::default()
        });
        self.assistant_gate_cache = Some((path, stamp, Arc::clone(&doc)));
        doc
    }

    fn is_task_waiting_for_user(&self, platform: &str, id: &str) -> bool {
        match platform {
            "antigravity" => self.agy.waiting.contains(id),
            "claude" => self.claude_waiting_ids.contains(id),
            _ => false,
        }
    }

    /// The app in front changed (`antigravity`, `codex`, `claude`, or `None`).
    /// Mirrors `setFrontmostApplication`: closes the other apps' visits and
    /// opens one for this app.
    pub fn record_foreground(&mut self, platform: Option<&str>, at_ms: i64) {
        let platform = platform.map(str::to_ascii_lowercase);
        for (other, history) in self.visits.iter_mut() {
            if Some(other.as_str()) == platform.as_deref() {
                continue;
            }
            if let Some(last) = history.last_mut() {
                if last.end_ms.is_none() {
                    last.end_ms = Some(at_ms);
                }
            }
        }
        if let Some(platform) = &platform {
            let history = self.visits.entry(platform.clone()).or_default();
            if history.last().is_none_or(|v| v.end_ms.is_some()) {
                history.retain(|v| at_ms - v.end_ms.unwrap_or(at_ms) < VISIT_HISTORY_MS);
                history.push(Visit { start_ms: at_ms, end_ms: None });
            }
        }
        if self.foreground_platform.as_deref() == Some("antigravity")
            && platform.as_deref() != Some("antigravity")
        {
            self.last_agy_cache_scan_ms = None;
        }
        self.foreground_platform = platform;
    }

    /// Whether the desktop app runs, and since when (process start time).
    pub fn set_app_state(&mut self, platform: &str, running: bool, launched_at_ms: Option<i64>) {
        self.apps.insert(platform.to_string(), AppState { running, launched_at_ms });
    }

    fn app(&self, platform: &str) -> AppState {
        // Without information from the host, assume the app runs.
        self.apps.get(platform).cloned().unwrap_or(AppState { running: true, launched_at_ms: None })
    }

    /// A task opened from TokenBar is read once its app shows it, however briefly.
    pub fn mark_opened(&mut self, platform: &str, id: &str, now_ms: i64) {
        let known = self.known_task(platform, id);
        let updated = known.as_ref().map(|t| t.completed_at_ms);
        let focus_id = known
            .as_ref()
            .and_then(|t| t.parent_id.clone())
            .or_else(|| {
                (platform == "antigravity")
                    .then(|| self.agy.sessions.get(id).and_then(|s| s.parent_conversation_id.clone()))
                    .flatten()
            })
            .unwrap_or_else(|| id.to_string());
        let effective = now_ms.max(updated.unwrap_or(0));
        self.opened_at.entry(platform.to_string()).or_default().insert(id.to_string(), effective);
        if platform == "antigravity" || platform == "claude" {
            let opens = self.opens.entry(platform.to_string()).or_default();
            opens.retain(|(_, at)| now_ms - at < VISIT_HISTORY_MS);
            opens.push((focus_id, now_ms));
        }
        if platform == "antigravity" {
            self.agy.mark_viewed(id, effective, now_ms, true);
        }
        if let Some(held) = self.held.get_mut(platform) {
            held.remove(id);
        }
        self.save_if_changed();
    }

    /// Hides a task without opening it, until a newer turn finishes.
    pub fn dismiss(&mut self, platform: &str, id: &str, now_ms: i64) {
        let completed = self.known_task(platform, id).map_or(now_ms, |t| t.completed_at_ms);
        let key = task_key(platform, id);
        if self.dismissed.insert(key, completed) != Some(completed) {
            self.persisted_dirty = true;
        }
        if platform == "antigravity" {
            self.agy.mark_viewed(id, now_ms, now_ms, false);
        }
        if let Some(held) = self.held.get_mut(platform) {
            held.remove(id);
        }
        self.save_if_changed();
    }

    pub fn dismiss_all(&mut self, now_ms: i64) {
        let unread: Vec<(String, String)> = self
            .previous
            .unread
            .iter()
            .map(|t| (t.platform.clone(), t.id.clone()))
            .collect();
        for (platform, id) in unread {
            self.dismiss(&platform, &id, now_ms);
        }
    }

    fn known_task(&self, platform: &str, id: &str) -> Option<DesktopUnreadTask> {
        self.reported
            .get(platform)
            .and_then(|tasks| tasks.iter().find(|t| t.id == id).cloned())
            .or_else(|| self.held.get(platform).and_then(|h| h.get(id)).map(|h| h.task.clone()))
    }

    pub fn poll(
        &mut self,
        codex_root: &Path,
        antigravity_root: &Path,
        claude_root: &Path,
        now_ms: i64,
    ) -> DesktopTaskSnapshot {
        let mut active: Vec<DesktopRunningTask> = Vec::new();
        let mut pinned_assistant: Option<DesktopPinnedAssistant> = None;
        let mut assistant_tasks: Vec<DesktopAssistantTask> = Vec::new();

        if self.is_platform_enabled("antigravity") {
            if let Some((unread, existing, running, assistant, managed_tasks)) =
                self.collect_antigravity(antigravity_root, now_ms)
            {
                self.running_ids.insert(
                    "antigravity".into(),
                    running.iter().filter(|t| !t.is_background).map(|t| t.id.clone()).collect(),
                );
                pinned_assistant = assistant;
                assistant_tasks = managed_tasks;
                active.extend(running);
                self.accept_shared("antigravity", unread, Some(existing), now_ms);
            }
        }
        if self.is_platform_enabled("codex") {
            if let Some((unread, running)) = self.collect_codex(codex_root, now_ms) {
                self.running_ids.insert(
                    "codex".into(),
                    running.iter().filter(|t| !t.is_background).map(|t| t.id.clone()).collect(),
                );
                active.extend(running);
                self.accept_shared("codex", unread, None, now_ms);
            }
        }
        if self.is_platform_enabled("claude") {
            if let Some((unread, existing, running)) = self.collect_claude(claude_root, now_ms) {
                self.running_ids.insert(
                    "claude".into(),
                    running.iter().filter(|t| !t.is_background).map(|t| t.id.clone()).collect(),
                );
                active.extend(running);
                self.accept_shared("claude", unread, Some(existing), now_ms);
            }
        }

        let mut unread: Vec<DesktopUnreadTask> = PLATFORMS
            .iter()
            .flat_map(|p| {
                if self.is_platform_enabled(p) {
                    self.publish(p, now_ms)
                } else {
                    Vec::new()
                }
            })
            .collect();
        if !self.dismissed.is_empty() {
            let dismissed = &self.dismissed;
            unread.retain(|t| {
                dismissed
                    .get(&task_key(&t.platform, &t.id))
                    .is_none_or(|&at| t.completed_at_ms > at)
            });
        }

        let blocking_keys: HashSet<String> = active
            .iter()
            .filter(|t| !t.is_background || t.blocks_completion)
            .map(|t| task_key(&t.platform, &t.id))
            .collect();
        let assistant_key = pinned_assistant
            .as_ref()
            .map(|a| task_key(&a.platform, &a.id));
        unread.retain(|t| {
            let key = task_key(&t.platform, &t.id);
            !blocking_keys.contains(&key) && assistant_key.as_deref() != Some(key.as_str())
        });

        if !unread.is_empty() {
            let gate_doc = self.load_assistant_gate();
            if gate_doc.assistant.enabled {
                let mut gated_unread = Vec::with_capacity(unread.len());
                for task in unread {
                    let key = task_key(&task.platform, &task.id);
                    let Some(entry) = gate_doc.gates.get(&key) else {
                        gated_unread.push(task);
                        continue;
                    };
                    if entry.status == "silent" && task.completed_at_ms <= entry.updated_at_ms.saturating_add(30_000) {
                        continue;
                    }
                    let is_reviewing = entry.status == "reviewing"
                        && now_ms < entry.expires_at_ms
                        && task.completed_at_ms <= entry.updated_at_ms.saturating_add(30_000)
                        && !self.is_task_waiting_for_user(&task.platform, &task.id);
                    if !is_reviewing {
                        gated_unread.push(task);
                        continue;
                    }
                    let already_fg = active
                        .iter()
                        .any(|r| !r.is_background && r.platform == task.platform && r.id == task.id);
                    if !already_fg {
                        active.push(DesktopRunningTask {
                            id: task.id.clone(),
                            platform: task.platform.clone(),
                            title: task.title.clone(),
                            workspace_path: task.workspace_path.clone(),
                            workspace_label: task.workspace_label.clone(),
                            started_at_ms: entry.turn_completed_at_ms.unwrap_or(task.completed_at_ms),
                            current_step: Some(
                                entry
                                    .activity
                                    .clone()
                                    .filter(|s| !s.trim().is_empty())
                                    .unwrap_or_else(|| "助手审阅中…".to_string()),
                            ),
                            is_background: false,
                            blocks_completion: true,
                        });
                    }
                }
                unread = gated_unread;
            }
        }

        active.sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms).then_with(|| a.id.cmp(&b.id)));
        let running: Vec<DesktopRunningTask> = active.iter().filter(|t| !t.is_background).cloned().collect();
        let running_keys: HashSet<String> = running.iter().map(|t| task_key(&t.platform, &t.id)).collect();
        unread.sort_by(|a, b| b.completed_at_ms.cmp(&a.completed_at_ms).then_with(|| a.id.cmp(&b.id)));
        let unread_keys: HashSet<String> = unread.iter().map(|t| task_key(&t.platform, &t.id)).collect();
        let background: Vec<DesktopRunningTask> = active
            .iter()
            .filter(|t| {
                let key = task_key(&t.platform, &t.id);
                t.is_background && !unread_keys.contains(&key) && !running_keys.contains(&key)
            })
            .cloned()
            .collect();

        // Drop dismissals that no longer match a reported or held task.
        if !self.dismissed.is_empty() {
            let live: HashSet<String> = PLATFORMS
                .iter()
                .flat_map(|p| {
                    let reported = self.reported.get(*p).into_iter().flatten().map(move |t| task_key(p, &t.id));
                    let held = self.held.get(*p).into_iter().flat_map(|h| h.keys()).map(move |id| task_key(p, id));
                    reported.chain(held).collect::<Vec<_>>()
                })
                .collect();
            let before = self.dismissed.len();
            self.dismissed.retain(|key, _| live.contains(key));
            if self.dismissed.len() != before {
                self.persisted_dirty = true;
            }
        }

        let mut by_platform = BTreeMap::new();
        for platform in PLATFORMS {
            if self.is_platform_enabled(platform) {
                by_platform.insert(platform.to_string(), DesktopPlatformCounts::default());
            }
        }
        for task in &running {
            by_platform.entry(task.platform.clone()).or_default().running += 1;
        }
        for task in &background {
            by_platform.entry(task.platform.clone()).or_default().background += 1;
        }
        for task in &unread {
            by_platform.entry(task.platform.clone()).or_default().unread += 1;
        }

        let mut snapshot = DesktopTaskSnapshot {
            generated_at_ms: now_ms,
            assistant: pinned_assistant,
            assistant_tasks,
            running,
            background,
            unread,
            recent: Vec::new(),
            by_platform,
        };
        snapshot.recent = self
            .recording_reads(&snapshot, now_ms)
            .into_iter()
            .filter(|task| self.is_platform_enabled(&task.platform))
            .collect();
        self.previous = snapshot.clone();
        self.save_if_changed();
        snapshot
    }

    pub fn poll_agy_cache_expiry(
        &mut self,
        antigravity_root: &Path,
        now_ms: i64,
    ) -> Vec<DesktopCacheExpiryAlert> {
        self.poll_agy_cache_expiry_with_window(antigravity_root, now_ms, false)
    }

    pub fn mark_agy_cache_expiry_notified(
        &mut self,
        session_id: &str,
        last_turn_ms: i64,
        delivered: bool,
        now_ms: i64,
    ) {
        self.agy_cache_in_flight.remove(session_id);
        if !delivered {
            return;
        }
        let cutoff = now_ms - AGY_CACHE_RETENTION_MS;
        let before = self.agy_cache_notified.len();
        self.agy_cache_notified.retain(|_, &mut ms| ms >= cutoff);
        if self.agy_cache_notified.len() != before {
            self.persisted_dirty = true;
        }
        let prev = self.agy_cache_notified.get(session_id).copied().unwrap_or(0);
        if last_turn_ms > prev {
            self.agy_cache_notified.insert(session_id.to_string(), last_turn_ms);
            self.persisted_dirty = true;
            self.save_if_changed();
        }
    }

    pub fn poll_agy_cache_expiry_with_window(
        &mut self,
        antigravity_root: &Path,
        now_ms: i64,
        force_window: bool,
    ) -> Vec<DesktopCacheExpiryAlert> {
        if !force_window {
            if let Some(last_ms) = self.last_agy_cache_scan_ms {
                if now_ms >= last_ms && now_ms - last_ms < AGY_CACHE_SCAN_THROTTLE_MS {
                    return Vec::new();
                }
            }
            if !is_agy_cache_reminder_window_ms(now_ms) {
                self.last_agy_cache_scan_ms = Some(now_ms);
                return Vec::new();
            }
        }
        self.last_agy_cache_scan_ms = Some(now_ms);
        self.agy_cache_in_flight
            .retain(|_, (_, sent_ms)| now_ms - *sent_ms < 120_000);

        let assistant_state = self.read_agy_assistant_state(antigravity_root);
        let assistant_id = assistant_state.assistant.as_ref().map(|(id, _)| id.as_str());
        let running_bg_origins: HashSet<String> = assistant_state
            .background_tasks
            .iter()
            .filter(|t| t.platform == "antigravity" && is_assistant_task_live(t, now_ms))
            .filter_map(|t| t.origin_session_id.clone())
            .collect();
        let fg_running = self.running_ids.get("antigravity").cloned().unwrap_or_default();
        let unread_ids: HashSet<String> = self
            .previous
            .unread
            .iter()
            .filter(|t| t.platform == "antigravity")
            .map(|t| t.id.clone())
            .collect();
        let agy_in_front = self.foreground_platform.as_deref() == Some("antigravity");
        let shown_id = self.agy.state.shown_session_id.clone();
        let brain = antigravity_root.join("brain");
        let sessions = Arc::clone(&self.agy.sessions);
        let mut repo_cache = HashMap::new();
        let mut alerts = Vec::new();

        for (id, session) in sessions.iter() {
            if session.archived
                || session.killed
                || session.parent_conversation_id.is_some()
                || assistant_id == Some(id.as_str())
            {
                continue;
            }
            if fg_running.contains(id) || self.agy_background_ids.contains(id) {
                continue;
            }
            if running_bg_origins.contains(id) || assistant_state.archive_on_stop_ids.contains(id) {
                continue;
            }
            if agy_in_front && shown_id.as_deref() == Some(id.as_str()) {
                continue;
            }
            if session.last_modified_ms.is_some_and(|m| now_ms - m > 4 * 60 * 60 * 1_000) {
                continue;
            }

            let transcript = agy_transcript(&brain, id);
            let Some(stamp) = file_stamp(&transcript).filter(|s| s.len > 0) else {
                continue;
            };
            let age_ms = now_ms - stamp.modified_ms;
            if !(42 * 60_000..=75 * 60_000).contains(&age_ms) {
                continue;
            }
            let signals = if let Some((cached_stamp, cached)) = self.agy_cache_signals.get(&transcript) {
                if cached_stamp == &stamp {
                    cached.clone()
                } else if let Some(parsed) = parse_agy_cache_signals(&transcript, stamp.len, &brain) {
                    self.agy_cache_signals
                        .insert(transcript.clone(), (stamp.clone(), parsed.clone()));
                    parsed
                } else {
                    continue;
                }
            } else if let Some(parsed) = parse_agy_cache_signals(&transcript, stamp.len, &brain) {
                self.agy_cache_signals
                    .insert(transcript.clone(), (stamp.clone(), parsed.clone()));
                parsed
            } else {
                continue;
            };

            let last_turn_ms = signals
                .last_turn_ms
                .or(session.last_modified_ms)
                .unwrap_or(stamp.modified_ms);
            let idle_minutes = ((now_ms - last_turn_ms).max(0)) / 60_000;
            if signals.last_prompt_tokens < AGY_CACHE_MIN_TOKENS
                || !(AGY_CACHE_MIN_IDLE_MIN..=AGY_CACHE_MAX_IDLE_MIN).contains(&idle_minutes)
            {
                continue;
            }
            let recorded_ms = self
                .agy_cache_notified
                .get(id)
                .copied()
                .unwrap_or(0)
                .max(assistant_state.legacy_cache_notified.get(id).copied().unwrap_or(0))
                .max(self.agy_cache_in_flight.get(id).map_or(0, |(t, _)| *t));
            if recorded_ms >= last_turn_ms {
                continue;
            }

            let mut reasons = Vec::new();
            if unread_ids.contains(id) {
                reasons.push("unread".to_string());
            }
            if signals.waiting_question || self.agy.waiting.contains(id) {
                reasons.push("waiting_question".to_string());
            }
            if assistant_state.watched_or_queued_ids.contains(id) {
                reasons.push("watched_or_queued".to_string());
            }
            if signals.edited_since_commit && has_dirty_touched_files(&signals.touched_files, &mut repo_cache) {
                reasons.push("uncommitted_changes".to_string());
            }
            if signals.human_turn_count >= 2 && !signals.last_turn_ran_git_push {
                reasons.push("multi_turn_active".to_string());
            }
            if reasons.is_empty() {
                continue;
            }

            let title = session
                .title
                .as_deref()
                .or_else(|| assistant_state.session_hints.get(&format!("antigravity/{id}")).map(String::as_str))
                .or(session.preview.as_deref())
                .or(signals.last_human_input.as_deref())
                .and_then(flattened)
                .unwrap_or_else(|| id.chars().take(8).collect());
            self.agy_cache_in_flight.insert(id.clone(), (last_turn_ms, now_ms));
            alerts.push(DesktopCacheExpiryAlert {
                id: id.clone(),
                platform: "antigravity".into(),
                title,
                workspace_path: session.workspace_path.clone(),
                prompt_tokens: signals.last_prompt_tokens,
                idle_minutes,
                approx_remaining_minutes: (60 - idle_minutes).max(1),
                last_turn_ms,
                reasons,
            });
        }
        if self.agy_cache_signals.len() > 64 {
            self.agy_cache_signals.clear();
        }
        alerts.sort_by(|a, b| {
            b.idle_minutes
                .cmp(&a.idle_minutes)
                .then_with(|| b.prompt_tokens.cmp(&a.prompt_tokens))
        });
        alerts
    }

    /// Holds the tasks the app no longer reports, unless opened from TokenBar.
    #[cfg(test)]
    fn accept(&mut self, platform: &str, tasks: Vec<DesktopUnreadTask>, existing: Option<HashSet<String>>, now_ms: i64) {
        self.accept_shared(platform, tasks, existing.map(Arc::new), now_ms);
    }

    fn accept_shared(
        &mut self,
        platform: &str,
        tasks: Vec<DesktopUnreadTask>,
        existing: Option<Arc<HashSet<String>>>,
        now_ms: i64,
    ) {
        let ids: HashSet<String> = tasks.iter().map(|t| t.id.clone()).collect();
        let opened = self.opened_at.entry(platform.to_string()).or_default();
        opened.retain(|_, at| now_ms - *at < READ_LAG_MS);
        let opened = opened.clone();
        let previous = self.reported.get(platform).cloned().unwrap_or_default();
        let held = self.held.entry(platform.to_string()).or_default();
        for task in previous {
            if !ids.contains(&task.id) && !opened.contains_key(&task.id) {
                held.insert(task.id.clone(), HeldTask { task, since_ms: now_ms });
            }
        }
        self.reported.insert(platform.to_string(), tasks);
        self.existing.insert(platform.to_string(), existing);
        self.release_held(platform, now_ms);
    }

    fn release_held(&mut self, platform: &str, now_ms: i64) {
        let Some(held) = self.held.get(platform) else {
            return;
        };
        if held.is_empty() {
            return;
        }
        let focus: Option<Vec<FocusChange>> = if platform == "antigravity"
            && !self.agy.state.focus_changes.is_empty()
        {
            Some(self.agy.state.focus_changes.clone())
        } else if platform == "claude" {
            self.claude_log_cache
                .as_ref()
                .filter(|(_, _, _, changes)| !changes.is_empty())
                .map(|(_, _, _, changes)| changes.clone())
        } else {
            None
        };
        let existing = self.existing.get(platform).and_then(|e| e.as_ref().map(Arc::clone));
        let keep: HashMap<String, HeldTask> = held
            .iter()
            .filter(|(id, hold)| {
                now_ms - hold.since_ms < HOLD_LIMIT_MS
                    && existing.as_ref().is_none_or(|e| e.contains(*id))
                    && !self.seen(&hold.task, platform, focus.as_deref(), now_ms)
            })
            .map(|(id, hold)| (id.clone(), hold.clone()))
            .collect();
        self.held.insert(platform.to_string(), keep);
    }

    /// Whether a visit that ended after the task finished read it. Without
    /// focus history, a visit reads every task once it lasts `READ_DWELL_MS`.
    fn seen(&self, task: &DesktopUnreadTask, platform: &str, focus: Option<&[FocusChange]>, now_ms: i64) -> bool {
        if platform == "antigravity" && self.agy.is_explicitly_read(&task.id) {
            return true;
        }
        if platform == "codex"
            && self
                .codex_activity_ms
                .get(&task.id)
                .is_some_and(|&at| at >= task.completed_at_ms)
        {
            return true;
        }
        let finished = task.completed_at_ms;
        self.visits.get(platform).into_iter().flatten().any(|visit| {
            let end = visit.end_ms.unwrap_or(now_ms);
            if end < finished {
                return false;
            }
            match focus {
                None => end - visit.start_ms >= READ_DWELL_MS,
                Some(focus) => self.visit_read(
                    task.parent_id.as_deref().unwrap_or(&task.id),
                    platform,
                    visit,
                    focus,
                    now_ms,
                ),
            }
        })
    }

    fn was_active_since(&self, platform: &str, since_ms: i64) -> bool {
        self.foreground_platform.as_deref() == Some(platform)
            || (since_ms > 0
                && self
                    .visits
                    .get(platform)
                    .into_iter()
                    .flatten()
                    .any(|v| v.end_ms.unwrap_or(i64::MAX) >= since_ms))
    }

    /// The visit read the session if it showed the session for `READ_DWELL_MS`,
    /// or the user switched to it or away from it.
    fn visit_read(&self, id: &str, platform: &str, visit: &Visit, focus: &[FocusChange], now_ms: i64) -> bool {
        let end = visit.end_ms.unwrap_or(now_ms);
        let mut shown = focus
            .iter()
            .rev()
            .find(|c| c.at_ms <= visit.start_ms - 1000)
            .and_then(|c| c.session_id.clone());
        let mut shown_since = visit.start_ms;
        let mut duration = 0;
        for change in focus.iter().filter(|c| c.at_ms > visit.start_ms - 1000 && c.at_ms <= end) {
            let at = change.at_ms.max(visit.start_ms);
            if shown.as_deref() == Some(id) {
                duration += at - shown_since;
            }
            if (shown.as_deref() == Some(id) || change.session_id.as_deref() == Some(id))
                && !self.is_open_switch(change, platform)
            {
                return true;
            }
            shown = change.session_id.clone();
            shown_since = at;
        }
        if shown.as_deref() == Some(id) {
            duration += end - shown_since;
        }
        duration >= READ_DWELL_MS
    }

    fn is_open_switch(&self, change: &FocusChange, platform: &str) -> bool {
        self.opens.get(platform).into_iter().flatten().any(|(id, at)| {
            (change.session_id.is_none() || change.session_id.as_deref() == Some(id.as_str()))
                && change.at_ms > at - 1000
                && change.at_ms < at + OPEN_SWITCH_LAG_MS
        })
    }

    /// Reported tasks plus held ones that are neither reported again nor
    /// running. Tasks just opened from TokenBar clear unless a newer turn
    /// finished after the click.
    fn publish(&mut self, platform: &str, now_ms: i64) -> Vec<DesktopUnreadTask> {
        let opened = self.opened_at.entry(platform.to_string()).or_default();
        opened.retain(|_, at| now_ms - *at < READ_LAG_MS);
        let opened = opened.clone();
        let reported_all = self.reported.get(platform).cloned().unwrap_or_default();
        let reported: Vec<DesktopUnreadTask> = reported_all
            .iter()
            .filter(|t| opened.get(&t.id).is_none_or(|&at| t.completed_at_ms > at))
            .cloned()
            .collect();
        let mut excluded: HashSet<String> = reported_all.iter().map(|t| t.id.clone()).collect();
        excluded.extend(self.running_ids.get(platform).cloned().unwrap_or_default());
        let held = self.held.entry(platform.to_string()).or_default();
        held.retain(|id, _| !excluded.contains(id) && !opened.contains_key(id));
        reported.into_iter().chain(held.values().map(|h| h.task.clone())).collect()
    }

    /// Port of `UnreadWidgetPublisher.recordingReads`.
    fn recording_reads(&mut self, next: &DesktopTaskSnapshot, now_ms: i64) -> Vec<DesktopRecentTask> {
        let hidden_key = self
            .active_agy_assistant_id
            .as_deref()
            .map(|id| task_key("antigravity", id));
        let is_hidden = |key: &str| hidden_key.as_deref() == Some(key);
        let current: HashSet<String> = next
            .unread
            .iter()
            .map(|t| task_key(&t.platform, &t.id))
            .chain(next.running.iter().chain(&next.background).map(|t| task_key(&t.platform, &t.id)))
            .collect();
        for task in self.previous.running.iter().chain(&self.previous.background) {
            let key = task_key(&task.platform, &task.id);
            if current.contains(&key) || is_hidden(&key) {
                continue;
            }
            let item = DesktopRecentTask {
                id: task.id.clone(),
                platform: task.platform.clone(),
                title: task.title.clone(),
                workspace_path: task.workspace_path.clone(),
                workspace_label: task.workspace_label.clone(),
                read_at_ms: now_ms,
            };
            self.finished_turns.insert(key, (item, now_ms));
        }
        self.finished_turns
            .retain(|key, _| !current.contains(key) && !is_hidden(key));
        let settled: Vec<DesktopRecentTask> = self
            .finished_turns
            .values()
            .filter(|(_, at)| now_ms - at >= FINISH_GRACE_MS)
            .map(|(item, _)| item.clone())
            .collect();
        for item in &settled {
            self.finished_turns.remove(&task_key(&item.platform, &item.id));
        }
        let mut read: Vec<DesktopRecentTask> = self
            .previous
            .unread
            .iter()
            .filter(|t| {
                let key = task_key(&t.platform, &t.id);
                !current.contains(&key) && !is_hidden(&key)
            })
            .map(|t| DesktopRecentTask {
                id: t.id.clone(),
                platform: t.platform.clone(),
                title: t.title.clone(),
                workspace_path: t.workspace_path.clone(),
                workspace_label: t.workspace_label.clone(),
                read_at_ms: now_ms,
            })
            .collect();
        read.extend(settled);
        let had_hidden_in_history = self
            .read_history
            .iter()
            .any(|t| is_hidden(&task_key(&t.platform, &t.id)));
        if !read.is_empty() || had_hidden_in_history {
            let mut excluded_keys: HashSet<String> = read.iter().map(|t| task_key(&t.platform, &t.id)).collect();
            if let Some(hk) = &hidden_key {
                excluded_keys.insert(hk.clone());
            }
            let mut history = read;
            history.extend(
                self.read_history
                    .iter()
                    .filter(|t| !excluded_keys.contains(&task_key(&t.platform, &t.id)))
                    .cloned(),
            );
            history.truncate(READ_HISTORY_LIMIT);
            if self.read_history != history {
                self.read_history = history;
                self.persisted_dirty = true;
            }
        }
        self.read_history
            .iter()
            .filter(|t| {
                let key = task_key(&t.platform, &t.id);
                !current.contains(&key) && !is_hidden(&key)
            })
            .take(RECENT_LIMIT)
            .cloned()
            .collect()
    }

    fn save_if_changed(&mut self) {
        let Some(path) = self.state_path.as_ref() else {
            self.persisted_dirty = false;
            self.agy.dirty = false;
            self.claude.dirty = false;
            return;
        };
        if !self.persisted_dirty && !self.agy.dirty && !self.claude.dirty {
            return;
        }
        let persisted = PersistedStateRef {
            antigravity: Some(&self.agy.state),
            claude: Some(&self.claude.state),
            dismissed: &self.dismissed,
            read_history: &self.read_history,
            agy_cache_notified: &self.agy_cache_notified,
        };
        let Ok(bytes) = serde_json::to_vec(&persisted) else {
            return;
        };
        self.persisted_dirty = false;
        self.agy.dirty = false;
        self.claude.dirty = false;
        if bytes == self.last_saved {
            return;
        }
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("tmp");
        if fs::write(&tmp, &bytes).is_ok() && fs::rename(&tmp, path).is_ok() {
            self.last_saved = bytes;
        }
    }

    // -- Antigravity ---------------------------------------------------------

    /// Unread tasks, unarchived conversation ids, running tasks, pinned assistant, and assistant-managed tasks.
    #[allow(clippy::type_complexity)]
    fn collect_antigravity(
        &mut self,
        root: &Path,
        now_ms: i64,
    ) -> Option<(
        Vec<DesktopUnreadTask>,
        Arc<HashSet<String>>,
        Vec<DesktopRunningTask>,
        Option<DesktopPinnedAssistant>,
        Vec<DesktopAssistantTask>,
    )> {
        let mut followed = HashSet::new();
        let (sessions, sessions_gen) = self.read_antigravity_sessions(root, now_ms, &mut followed)?;
        let sessions_changed = sessions_gen != self.agy_last_sessions_gen;
        self.agy_last_sessions_gen = sessions_gen;
        let brain = root.join("brain");
        let app = self.app("antigravity");
        let external_bg = if app.running {
            self.read_external_background_tasks(
                root,
                "antigravity",
                now_ms,
                sessions.len() <= AGY_SMALL_ROOT_SET_LIMIT,
            )
        } else {
            HashMap::new()
        };
        let mut running = Vec::new();
        let mut foreground_ids = HashSet::new();
        let mut waiting = HashSet::new();
        let mut next_background_ids = HashSet::new();
        let mut blocking_background_ids = HashSet::new();
        let mut cold_idle_conv_ids: Vec<&str> = Vec::new();
        let check_all_conv_dbs = sessions_changed || sessions.len() <= AGY_SMALL_ROOT_SET_LIMIT;

        for session in sessions.values() {
            if session.archived || session.killed || !app.running {
                continue;
            }
            let external_task = external_bg.get(&session.id);
            let modified_since_launch = app.launched_at_ms.is_some_and(|launched| {
                session
                    .last_modified_ms
                    .is_some_and(|m| m >= launched.saturating_sub(60_000))
            });
            let wants_status_check = session.active_status
                || session.has_active_delegation
                || session.not_fully_idle
                || external_task.is_some()
                || self.agy_background_ids.contains(&session.id)
                || self.agy.waiting.contains(&session.id)
                || modified_since_launch
                || session
                    .last_modified_ms
                    .is_some_and(|m| now_ms - m < STATUS_CHECK_WINDOW_MS);
            if !wants_status_check {
                continue;
            }

            if session.active_status || session.has_active_delegation {
                let title = session_title(session.title.as_deref(), session.preview.as_deref(), "Antigravity 会话");
                let workspace_label = session
                    .workspace_path
                    .as_deref()
                    .and_then(workspace_basename)
                    .map(str::to_string);
                if !session.active_status && session.delegation_activity.is_some() {
                    foreground_ids.insert(session.id.clone());
                    running.push(DesktopRunningTask {
                        id: session.id.clone(),
                        platform: "antigravity".into(),
                        title,
                        workspace_path: session.workspace_path.clone(),
                        workspace_label,
                        started_at_ms: session
                            .last_user_input_ms
                            .or(session.delegation_started_ms)
                            .or(session.last_modified_ms)
                            .unwrap_or(now_ms),
                        current_step: session.delegation_activity.clone(),
                        is_background: false,
                        blocks_completion: true,
                    });
                    continue;
                }
                let transcript = agy_transcript(&brain, &session.id);
                let stamp = file_stamp(&transcript);
                let mut activity = None;
                if let Some(stamp) = &stamp {
                    followed.insert(transcript.clone());
                    let (turn_waiting, turn_activity) = {
                        let turn = self.agy_turn(&transcript, stamp.len);
                        (turn.waiting, turn.activity())
                    };
                    if session.active_status && turn_waiting {
                        waiting.insert(session.id.clone());
                        if let Some((ext_started, ext_step)) = external_task {
                            let ext_blocks = !session
                                .last_user_input_ms
                                .is_some_and(|u| *ext_started + 1_000 < u)
                                && now_ms.saturating_sub(*ext_started) < AGY_BG_COMPLETION_HOLD_MS;
                            next_background_ids.insert(session.id.clone());
                            if ext_blocks {
                                blocking_background_ids.insert(session.id.clone());
                            }
                            running.push(DesktopRunningTask {
                                id: session.id.clone(),
                                platform: "antigravity".into(),
                                title,
                                workspace_path: session.workspace_path.clone(),
                                workspace_label,
                                started_at_ms: *ext_started,
                                current_step: (!ext_step.is_empty()).then(|| ext_step.clone()),
                                is_background: true,
                                blocks_completion: ext_blocks,
                            });
                        }
                        continue;
                    }
                    activity = turn_activity;
                }

                let latest_activity = session
                    .last_modified_ms
                    .unwrap_or(0)
                    .max(stamp.as_ref().map_or(0, |s| s.modified_ms));
                let root_running = session.active_status && now_ms - latest_activity < QUIET_LIMIT_MS;
                if root_running || session.has_active_delegation {
                    foreground_ids.insert(session.id.clone());
                    let current_step = if root_running {
                        activity.or_else(|| session.delegation_activity.clone())
                    } else {
                        session.delegation_activity.clone().or(activity)
                    };
                    running.push(DesktopRunningTask {
                        id: session.id.clone(),
                        platform: "antigravity".into(),
                        title,
                        workspace_path: session.workspace_path.clone(),
                        workspace_label,
                        started_at_ms: session
                            .last_user_input_ms
                            .or(session.delegation_started_ms)
                            .or(session.last_modified_ms)
                            .unwrap_or(now_ms),
                        current_step,
                        is_background: false,
                        blocks_completion: true,
                    });
                    continue;
                }
            }

            // Do not gate behind `session.not_fully_idle`: `IsDaemon: true` tasks set
            // `not_fully_idle = 0` on the summary row while keeping `steps.status = 2`.
            let is_hot_conv = check_all_conv_dbs
                || session.not_fully_idle
                || external_task.is_some()
                || self.agy_background_ids.contains(&session.id)
                || self.agy.waiting.contains(&session.id)
                || session
                    .last_modified_ms
                    .is_some_and(|m| now_ms.saturating_sub(m) < AGY_HOT_CONV_DB_WINDOW_MS);
            if !is_hot_conv && self.has_empty_cached_conv_db(root, &session.id) {
                cold_idle_conv_ids.push(session.id.as_str());
                continue;
            }
            let db_running_steps = self.read_agy_running_steps(root, &session.id);
            let db_background = if db_running_steps.is_empty() {
                None
            } else {
                let transcript = agy_transcript(&brain, &session.id);
                let stamp = file_stamp(&transcript);
                if stamp.is_some() {
                    followed.insert(transcript.clone());
                }
                self.agy_background_for_steps(
                    &transcript,
                    stamp.as_ref().map_or(0, |s| s.len),
                    &db_running_steps,
                    session.last_modified_ms,
                    app.launched_at_ms,
                    session.last_user_input_ms,
                    session.last_user_input_step_index,
                    now_ms,
                )
            };
            if external_task.is_some() || db_background.is_some() {
                let title = session_title(session.title.as_deref(), session.preview.as_deref(), "Antigravity 会话");
                let workspace_label = session
                    .workspace_path
                    .as_deref()
                    .and_then(workspace_basename)
                    .map(str::to_string);
                next_background_ids.insert(session.id.clone());
                let mut started_candidates = Vec::new();
                let mut parts: Vec<String> = Vec::new();
                let mut blocks_completion = false;
                if let Some((ext_started, ext_step)) = external_task {
                    started_candidates.push(*ext_started);
                    if !ext_step.is_empty() {
                        parts.push(ext_step.clone());
                    }
                    if !session
                        .last_user_input_ms
                        .is_some_and(|u| *ext_started + 1_000 < u)
                        && now_ms.saturating_sub(*ext_started) < AGY_BG_COMPLETION_HOLD_MS
                    {
                        blocks_completion = true;
                    }
                }
                if let Some((bg_started, bg_step, bg_blocks)) = db_background {
                    started_candidates.push(bg_started);
                    if let Some(bg_step) = bg_step {
                        if !parts.contains(&bg_step) {
                            parts.push(bg_step);
                        }
                    }
                    if bg_blocks {
                        blocks_completion = true;
                    }
                }
                if blocks_completion {
                    blocking_background_ids.insert(session.id.clone());
                }
                running.push(DesktopRunningTask {
                    id: session.id.clone(),
                    platform: "antigravity".into(),
                    title,
                    workspace_path: session.workspace_path.clone(),
                    workspace_label,
                    started_at_ms: started_candidates
                        .into_iter()
                        .min()
                        .or(session.last_user_input_ms)
                        .or(session.last_modified_ms)
                        .unwrap_or(now_ms),
                    current_step: (!parts.is_empty()).then(|| parts.join(" · ")),
                    is_background: true,
                    blocks_completion,
                });
            }
        }

        // Low-frequency round-robin re-verification of older idle conv DBs verified empty.
        if !cold_idle_conv_ids.is_empty() {
            self.agy_cold_conv_db_tick = self.agy_cold_conv_db_tick.wrapping_add(1);
            if self.agy_cold_conv_db_tick % AGY_COLD_STRIDE_BG == 0 {
                cold_idle_conv_ids.sort_unstable();
                let count = cold_idle_conv_ids.len();
                let batch = AGY_COLD_CONV_DB_BATCH.min(count);
                let start = self.agy_cold_conv_db_cursor % count;
                self.agy_cold_conv_db_cursor = (start + batch) % count;
                for offset in 0..batch {
                    let id = cold_idle_conv_ids[(start + offset) % count];
                    let db_running_steps = self.read_agy_running_steps(root, id);
                    if db_running_steps.is_empty() {
                        continue;
                    }
                    let Some(session) = sessions.get(id) else {
                        continue;
                    };
                    let transcript = agy_transcript(&brain, id);
                    let stamp = file_stamp(&transcript);
                    if stamp.is_some() {
                        followed.insert(transcript.clone());
                    }
                    if let Some((bg_started, bg_step, bg_blocks)) = self.agy_background_for_steps(
                        &transcript,
                        stamp.as_ref().map_or(0, |s| s.len),
                        &db_running_steps,
                        session.last_modified_ms,
                        app.launched_at_ms,
                        session.last_user_input_ms,
                        session.last_user_input_step_index,
                        now_ms,
                    ) {
                        let title = session_title(session.title.as_deref(), session.preview.as_deref(), "Antigravity 会话");
                        let workspace_label = session
                            .workspace_path
                            .as_deref()
                            .and_then(workspace_basename)
                            .map(str::to_string);
                        next_background_ids.insert(session.id.clone());
                        if bg_blocks {
                            blocking_background_ids.insert(session.id.clone());
                        }
                        running.push(DesktopRunningTask {
                            id: session.id.clone(),
                            platform: "antigravity".into(),
                            title,
                            workspace_path: session.workspace_path.clone(),
                            workspace_label,
                            started_at_ms: bg_started,
                            current_step: bg_step,
                            is_background: true,
                            blocks_completion: bg_blocks,
                        });
                    }
                }
            }
        }
        self.agy_background_ids = next_background_ids;

        let active_running_ids: HashSet<String> = foreground_ids
            .union(&blocking_background_ids)
            .cloned()
            .collect();
        let active = self.was_active_since("antigravity", self.previous.generated_at_ms);
        let mut unread_ids = self
            .agy
            .update_shared(&sessions, &active_running_ids, &waiting, active, now_ms);
        let mut cancelled_ids = Vec::new();
        for id in &unread_ids {
            if waiting.contains(id) || sessions.get(id).is_some_and(|s| s.marked_as_unread) {
                continue;
            }
            if self
                .read_agy_step_summary(root, id)
                .is_some_and(|(_, last_status, _)| matches!(last_status, Some(6 | 12)))
            {
                cancelled_ids.push(id.clone());
            }
        }
        for id in cancelled_ids {
            let last_ms = sessions.get(&id).and_then(|s| s.last_modified_ms).unwrap_or(0);
            if last_ms > 0 {
                self.agy.mark_viewed(&id, last_ms, now_ms, false);
            }
            unread_ids.remove(&id);
        }
        let assistant_state = self.read_agy_assistant_state(root);
        let assistant_id = assistant_state.assistant.as_ref().map(|(id, _)| id.clone());
        self.active_agy_assistant_id = assistant_id.clone();
        if let Some(aid) = &assistant_id {
            unread_ids.remove(aid);
            if let Some(session) = sessions.get(aid) {
                let target_s = session.last_modified_s;
                let already_covered = target_s > 0
                    && !self.agy.state.unseen_view_millis.contains_key(aid)
                    && !self.agy.state.waiting_unread_ids.contains(aid)
                    && self
                        .agy
                        .state
                        .viewed_seconds
                        .get(aid)
                        .copied()
                        .unwrap_or(0)
                        .max(session.last_user_view_s.unwrap_or(0))
                        >= target_s;
                if target_s > 0 && !already_covered {
                    let last_ms = session.last_modified_ms.unwrap_or(target_s * 1_000);
                    self.agy.mark_viewed(aid, last_ms, now_ms, false);
                }
            }
        }
        let pinned_assistant = assistant_state.assistant.as_ref().map(|(aid, configured_title)| {
            let session = sessions.get(aid);
            let running_task = running.iter().find(|t| &t.id == aid);
            let workspace_path = running_task
                .and_then(|t| t.workspace_path.clone())
                .or_else(|| session.and_then(|s| s.workspace_path.clone()));
            let workspace_label = workspace_path
                .as_deref()
                .and_then(workspace_basename)
                .map(str::to_string);
            DesktopPinnedAssistant {
                id: aid.clone(),
                platform: "antigravity".into(),
                title: session
                    .and_then(|s| s.title.clone())
                    .or_else(|| configured_title.clone())
                    .unwrap_or_else(|| "AGY助手".into()),
                workspace_path,
                workspace_label,
                is_running: running_task.is_some(),
                is_background: running_task.is_some_and(|t| t.is_background),
                started_at_ms: running_task.map(|t| t.started_at_ms),
                current_step: running_task.and_then(|t| t.current_step.clone()),
            }
        });
        let mut assistant_tasks: Vec<DesktopAssistantTask> = assistant_state
            .background_tasks
            .iter()
            .filter(|task| is_assistant_task_live(task, now_ms))
            .map(|task| {
                let origin_session = (task.platform == "antigravity")
                    .then(|| task.origin_session_id.as_deref().and_then(|id| sessions.get(id)))
                    .flatten();
                let origin_title = origin_session
                    .and_then(|s| s.title.clone())
                    .or_else(|| {
                        task.origin_session_id
                            .as_deref()
                            .and_then(|id| assistant_state.session_hints.get(&format!("{}/{id}", task.platform)))
                            .cloned()
                    });
                let workspace_path = task
                    .cwd
                    .clone()
                    .or_else(|| origin_session.and_then(|s| s.workspace_path.clone()));
                let workspace_label = workspace_path
                    .as_deref()
                    .and_then(workspace_basename)
                    .map(str::to_string);
                let custom_note = task
                    .activity
                    .as_deref()
                    .map(|s| s.strip_prefix("助手托管 · ").map(str::trim).unwrap_or(s))
                    .filter(|s| !s.is_empty() && *s != task.name)
                    .map(str::to_string);
                let mut detail_parts = Vec::new();
                if let Some(note) = custom_note {
                    detail_parts.push(note);
                }
                if let Some(context) = origin_title.clone().or_else(|| workspace_label.clone()) {
                    detail_parts.push(context);
                }
                DesktopAssistantTask {
                    id: task.id.clone(),
                    platform: task.platform.clone(),
                    origin_session_id: task.origin_session_id.clone(),
                    origin_session_title: origin_title,
                    name: task.name.clone(),
                    detail: (!detail_parts.is_empty()).then(|| detail_parts.join(" · ")),
                    workspace_path,
                    workspace_label,
                    log_path: task.log_path.clone(),
                    started_at_ms: task.started_at_ms.unwrap_or(now_ms),
                }
            })
            .collect();
        assistant_tasks.sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms).then_with(|| a.id.cmp(&b.id)));
        if let Some(aid) = &assistant_id {
            running.retain(|t| &t.id != aid);
        }
        let mut unread = Vec::new();
        for id in unread_ids {
            let Some(session) = sessions.get(&id) else {
                continue;
            };
            let transcript = agy_transcript(&brain, &id);
            let (prompt, reply, user_input, last_ms, duration_ms) =
                if let Some(stamp) = file_stamp(&transcript) {
                    followed.insert(transcript.clone());
                    let turn = self.agy_turn(&transcript, stamp.len);
                    (
                        turn.prompt.clone(),
                        turn.reply.clone(),
                        turn.user_input.clone(),
                        turn.last_ms,
                        turn.duration_ms(),
                    )
                } else {
                    (None, None, None, None, None)
                };
            unread.push(DesktopUnreadTask {
                id: id.clone(),
                platform: "antigravity".into(),
                title: session_title(session.title.as_deref(), prompt.as_deref(), "Antigravity 会话"),
                workspace_path: session.workspace_path.clone(),
                workspace_label: session.workspace_path.as_deref().and_then(workspace_basename).map(str::to_string),
                completed_at_ms: session.last_modified_ms.or(last_ms).unwrap_or(0),
                turn_duration_ms: duration_ms,
                last_user_prompt: prompt,
                last_reply_preview: reply
                    .or(user_input)
                    .or_else(|| session.preview.as_deref().and_then(reply_summary)),
                parent_id: session.parent_conversation_id.clone(),
            });
        }
        self.agy_turns.retain(|p, _| followed.contains(p));
        self.agy_backgrounds.retain(|p, _| followed.contains(p));
        let conv_db_limit = (sessions.len() + 64).max(AGY_CONV_DB_CACHE_MAX);
        if sessions_changed || self.agy_conv_db_cache.len() > conv_db_limit {
            let conv_dir = root.join("conversations");
            self.agy_conv_db_cache.retain(|path, _| {
                if !path.starts_with(&conv_dir) {
                    return false;
                }
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|id| sessions.get(id).is_some_and(|s| !s.archived))
            });
        }
        let existing = match &self.agy_existing_cache {
            Some((cached_gen, cached_aid, cached_set))
                if *cached_gen == sessions_gen && *cached_aid == assistant_id =>
            {
                Arc::clone(cached_set)
            }
            _ => {
                let set = Arc::new(
                    sessions
                        .values()
                        .filter(|s| !s.archived && assistant_id.as_deref() != Some(s.id.as_str()))
                        .map(|s| s.id.clone())
                        .collect(),
                );
                self.agy_existing_cache = Some((sessions_gen, assistant_id, Arc::clone(&set)));
                set
            }
        };
        Some((unread, existing, running, pinned_assistant, assistant_tasks))
    }

    fn agy_turn(&mut self, path: &Path, len: u64) -> &AgyTurn {
        let needs_reload = match self.agy_turns.get(path) {
            Some(known) if known.offset == len => false,
            _ => true,
        };
        if needs_reload {
            if let Some(known) = self.agy_turns.get(path).filter(|k| k.offset < len).cloned() {
                let next = advance_lines(path, known.offset, len, known, |progress, line| {
                    if line.contains("\"USER_INPUT\"")
                        || line.contains("\"PLANNER_RESPONSE\"")
                        || line.contains("\"GENERIC\"")
                    {
                        progress.turn.apply(line);
                    }
                });
                self.agy_turns.insert(path.to_path_buf(), next);
            } else {
                // Collect lines back to the prompt that opened the latest turn.
                let mut collected: Vec<String> = Vec::new();
                let offset = scan_backward(path, len, |line| {
                    if !(line.contains("\"USER_INPUT\"")
                        || line.contains("\"PLANNER_RESPONSE\"")
                        || line.contains("\"GENERIC\""))
                    {
                        return false;
                    }
                    collected.push(line.to_string());
                    agy_is_prompt(line)
                });
                let mut turn = AgyTurn::default();
                for line in collected.iter().rev() {
                    turn.apply(line);
                }
                self.agy_turns
                    .insert(path.to_path_buf(), AgyTurnProgress { offset, turn });
            }
        }
        &self.agy_turns.get(path).expect("inserted").turn
    }

    #[allow(clippy::too_many_arguments)]
    fn agy_background_for_steps(
        &mut self,
        path: &Path,
        len: u64,
        db_running_steps: &BTreeMap<i64, Option<i64>>,
        fallback_started_ms: Option<i64>,
        launched_at_ms: Option<i64>,
        last_user_input_ms: Option<i64>,
        last_user_input_step_index: Option<i64>,
        now_ms: i64,
    ) -> Option<(i64, Option<String>, bool)> {
        let progress = if len > 0 {
            let known = self
                .agy_backgrounds
                .get(path)
                .filter(|k| k.offset <= len)
                .cloned()
                .unwrap_or_else(|| AgyBackgroundProgress {
                    offset: len.saturating_sub(MAX_SCAN_BYTES),
                    ..AgyBackgroundProgress::default()
                });
            let next = if known.offset < len {
                advance_lines(path, known.offset, len, known, |p, line| p.apply(line))
            } else {
                known
            };
            self.agy_backgrounds.insert(path.to_path_buf(), next.clone());
            Some(next)
        } else {
            None
        };

        let turn_start_step = last_user_input_step_index
            .unwrap_or(0)
            .max(progress.as_ref().and_then(|p| p.latest_user_step_index).unwrap_or(0));
        let mut min_started: Option<i64> = None;
        let mut activities: Vec<String> = Vec::new();
        let mut blocks_completion = false;
        for (&step_idx, &db_started_ms) in db_running_steps {
            let step_info = progress.as_ref().and_then(|p| p.steps.get(&step_idx));
            let Some(started_ms) = step_info
                .and_then(|s| s.started_ms)
                .or(db_started_ms)
                .or(fallback_started_ms)
            else {
                continue;
            };
            if launched_at_ms.is_some_and(|launched| started_ms <= launched) {
                continue;
            }
            min_started = Some(min_started.map_or(started_ms, |cur| cur.min(started_ms)));
            if let Some(act) = step_info.and_then(AgyBackgroundStep::activity) {
                if !activities.contains(&act) {
                    activities.push(act);
                }
            }
            let is_daemon = step_info.is_some_and(|s| s.is_daemon);
            let from_previous_turn = step_idx < turn_start_step
                || last_user_input_ms.is_some_and(|u| started_ms + 1_000 < u);
            let within_hold = now_ms.saturating_sub(started_ms) < AGY_BG_COMPLETION_HOLD_MS;
            if !is_daemon && !from_previous_turn && within_hold {
                blocks_completion = true;
            }
        }
        let started_ms = min_started?;
        Some((
            started_ms,
            (!activities.is_empty()).then(|| activities.join(" · ")),
            blocks_completion,
        ))
    }

    fn has_empty_cached_conv_db(&self, root: &Path, id: &str) -> bool {
        if !is_safe_agy_id(id) {
            return true;
        }
        let db_path = root.join("conversations").join(format!("{id}.db"));
        match self.agy_conv_db_cache.get(&db_path) {
            Some(AgyConvDbSlot::Missing) => true,
            Some(AgyConvDbSlot::Present(e)) => {
                !e.needs_post_tick_verify && e.running_steps.is_empty()
            }
            None => false,
        }
    }

    fn read_agy_conv_db_cached(&mut self, root: &Path, id: &str) -> Option<&AgyConvDbEntry> {
        if !is_safe_agy_id(id) {
            return None;
        }
        let db_path = root.join("conversations").join(format!("{id}.db"));
        let Some(db_stamp) = file_stamp_if_file(&db_path) else {
            self.agy_conv_db_cache.insert(db_path, AgyConvDbSlot::Missing);
            return None;
        };
        let wal_stamp = file_stamp(&wal_path_for(&db_path));
        let cache_hit = match self.agy_conv_db_cache.get_mut(&db_path) {
            Some(AgyConvDbSlot::Present(cached)) => sqlite_db_cache_valid(
                &db_path,
                &db_stamp,
                wal_stamp.as_ref(),
                &cached.db_stamp,
                cached.wal_stamp.as_ref(),
                cached.change_counter,
                cached.wal_sig.as_ref(),
                &mut cached.needs_post_tick_verify,
            ),
            _ => false,
        };
        if cache_hit {
            return match self.agy_conv_db_cache.get(&db_path) {
                Some(AgyConvDbSlot::Present(entry)) => Some(entry),
                _ => None,
            };
        }

        let latest_mtime_ms = Some(
            db_stamp
                .modified_ms
                .max(wal_stamp.as_ref().map_or(0, |s| s.modified_ms)),
        )
        .filter(|&ms| ms > 0);
        let conn = open_sqlite_readonly(&db_path)?;
        let cols = column_names(&conn, "steps");
        let (last_step_status, running_steps) = if cols.contains("idx") && cols.contains("status") {
            let last_status = conn
                .query_row("SELECT status FROM steps ORDER BY idx DESC LIMIT 1", [], |row| {
                    row.get::<_, i64>(0)
                })
                .ok();
            let mut running = BTreeMap::new();
            let sql = if cols.contains("metadata") {
                "SELECT idx, metadata FROM steps WHERE status = 2 ORDER BY idx"
            } else {
                "SELECT idx, NULL FROM steps WHERE status = 2 ORDER BY idx"
            };
            if let Ok(mut stmt) = conn.prepare(sql) {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<Vec<u8>>>(1)?,
                    ))
                }) {
                    for (idx, metadata) in rows.flatten() {
                        let started_ms = metadata
                            .as_deref()
                            .and_then(crate::antigravity::step_started_at_ms);
                        running.insert(idx, started_ms);
                    }
                }
            }
            (last_status, running)
        } else {
            (None, BTreeMap::new())
        };
        drop(conn);
        let change_counter = sqlite_change_counter(&db_path);
        let wal_sig = wal_stamp
            .as_ref()
            .filter(|w| w.len > 0)
            .and_then(|_| sqlite_wal_signature(&db_path));
        let needs_post_tick_verify = sqlite_needs_post_tick_verify(&db_stamp, wal_stamp.as_ref());
        self.agy_conv_db_cache.insert(
            db_path.clone(),
            AgyConvDbSlot::Present(AgyConvDbEntry {
                db_stamp,
                wal_stamp,
                change_counter,
                wal_sig,
                needs_post_tick_verify,
                latest_mtime_ms,
                last_step_status,
                running_steps,
            }),
        );
        match self.agy_conv_db_cache.get(&db_path) {
            Some(AgyConvDbSlot::Present(entry)) => Some(entry),
            _ => None,
        }
    }

    /// Returns `(has_running_steps, last_step_status, latest_db_mtime_ms)` for `conversations/<id>.db`.
    fn read_agy_step_summary(&mut self, root: &Path, id: &str) -> Option<(bool, Option<i64>, Option<i64>)> {
        let entry = self.read_agy_conv_db_cached(root, id)?;
        Some((
            !entry.running_steps.is_empty(),
            entry.last_step_status,
            entry.latest_mtime_ms,
        ))
    }

    fn read_agy_running_steps(&mut self, root: &Path, id: &str) -> BTreeMap<i64, Option<i64>> {
        self.read_agy_conv_db_cached(root, id)
            .map(|e| e.running_steps.clone())
            .unwrap_or_default()
    }

    fn agy_assistant_state_path_and_stamp(&self, root: &Path) -> Option<(PathBuf, FileStamp)> {
        let local = root.join("assistant/state.json");
        if let Some(stamp) = file_stamp_if_file(&local) {
            return Some((local, stamp));
        }
        if let Some(override_path) = self.assistant_gate_path_override.as_ref() {
            if let Some(stamp) = file_stamp_if_file(override_path) {
                return Some((override_path.clone(), stamp));
            }
        }
        let state_path = self.state_path.as_ref()?;
        if let Some(dir) = std::env::var_os("AGENT_ASSISTANT_HOME").filter(|s| !s.is_empty()) {
            let path = PathBuf::from(dir).join("state.json");
            if let Some(stamp) = file_stamp_if_file(&path) {
                return Some((path, stamp));
            }
        }
        if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
            let path = PathBuf::from(home).join(".gemini/antigravity/assistant/state.json");
            if let Some(stamp) = file_stamp_if_file(&path) {
                return Some((path, stamp));
            }
        }
        if let Some(gate) = std::env::var_os("TOKENBAR_ASSISTANT_GATE_PATH").filter(|s| !s.is_empty()) {
            let path = PathBuf::from(gate);
            if let Some(stamp) = file_stamp_if_file(&path) {
                return Some((path, stamp));
            }
        }
        if let Some(sibling) = state_path.parent().map(|p| p.join("assistant-gate.json")) {
            if let Some(stamp) = file_stamp_if_file(&sibling) {
                return Some((sibling, stamp));
            }
        }
        #[cfg(windows)]
        if let Some(appdata) = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA")) {
            let path = PathBuf::from(appdata).join("TokenBar/assistant-gate.json");
            if let Some(stamp) = file_stamp_if_file(&path) {
                return Some((path, stamp));
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(home) = std::env::var_os("HOME") {
            let path = PathBuf::from(home).join("Library/Application Support/TokenBar/assistant-gate.json");
            if let Some(stamp) = file_stamp_if_file(&path) {
                return Some((path, stamp));
            }
        }
        None
    }

    fn read_agy_assistant_state(&mut self, root: &Path) -> Arc<AgyAssistantParsedState> {
        let Some((path, stamp)) = self.agy_assistant_state_path_and_stamp(root) else {
            self.agy_assistant_cache = None;
            return Arc::new(AgyAssistantParsedState::default());
        };
        let stamp_opt = Some(stamp);
        if let Some((cached_path, cached_stamp, cached_state)) = &self.agy_assistant_cache {
            if cached_path == &path && cached_stamp == &stamp_opt {
                return Arc::clone(cached_state);
            }
        }
        let parsed = Arc::new(
            stamp_opt
                .as_ref()
                .filter(|s| s.len <= 1024 * 1024)
                .and_then(|_| fs::read(&path).ok())
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .map(|json| parse_agy_assistant_state(&json))
                .unwrap_or_default(),
        );
        self.agy_assistant_cache = Some((path, stamp_opt, Arc::clone(&parsed)));
        parsed
    }

    fn external_background_tasks_dir(
        &mut self,
        root: &Path,
        now_ms: i64,
        force_check: bool,
    ) -> Option<PathBuf> {
        if !force_check {
            if let Some((cached_root, checked_at_ms, cached_dir)) = &self.external_bg_dir_cache {
                if cached_root == root
                    && now_ms >= *checked_at_ms
                    && now_ms - *checked_at_ms < EXTERNAL_BG_DIR_TTL_MS
                {
                    return cached_dir.clone();
                }
            }
        }
        let local = root.join("background-tasks");
        let found = if local.is_dir() {
            Some(local)
        } else if let Some(state_path) = self.state_path.as_ref() {
            if let Some(dir) = std::env::var_os("TOKENBAR_BACKGROUND_TASKS_DIR").filter(|s| !s.is_empty()) {
                let path = PathBuf::from(dir);
                path.is_dir().then_some(path)
            } else {
                None
            }
            .or_else(|| {
                state_path
                    .parent()
                    .map(|p| p.join("background-tasks"))
                    .filter(|p| p.is_dir())
            })
            .or_else(|| {
                #[cfg(windows)]
                {
                    std::env::var_os("LOCALAPPDATA")
                        .or_else(|| std::env::var_os("APPDATA"))
                        .map(|a| PathBuf::from(a).join("TokenBar/background-tasks"))
                        .filter(|p| p.is_dir())
                }
                #[cfg(target_os = "macos")]
                {
                    std::env::var_os("HOME")
                        .map(|h| PathBuf::from(h).join("Library/Application Support/TokenBar/background-tasks"))
                        .filter(|p| p.is_dir())
                }
                #[cfg(not(any(windows, target_os = "macos")))]
                {
                    None
                }
            })
        } else {
            None
        };
        self.external_bg_dir_cache = Some((root.to_path_buf(), now_ms, found.clone()));
        found
    }

    fn read_external_background_tasks(
        &mut self,
        root: &Path,
        platform: &str,
        now_ms: i64,
        force_dir_check: bool,
    ) -> HashMap<String, (i64, String)> {
        let Some(dir) = self.external_background_tasks_dir(root, now_ms, force_dir_check) else {
            return HashMap::new();
        };
        let Ok(entries) = fs::read_dir(&dir) else {
            return HashMap::new();
        };
        let mut live_paths = HashSet::new();
        let mut grouped: HashMap<String, Vec<(i64, String, String)>> = HashMap::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("assistant-"))
            {
                continue;
            }
            let Some(stamp) = file_stamp_if_file(&path) else {
                continue;
            };
            if stamp.len > 64 * 1024 {
                continue;
            }
            live_paths.insert(path.clone());
            let record_opt = match self.external_bg_cache.get(&path) {
                Some((cached_stamp, cached)) if cached_stamp == &stamp => cached.clone(),
                _ => {
                    let parsed = parse_external_bg_task_file(&path);
                    self.external_bg_cache
                        .insert(path, (stamp, parsed.clone()));
                    parsed
                }
            };
            let Some(rec) = record_opt else {
                continue;
            };
            if rec.platform != platform || now_ms - rec.created_ms >= HOLD_LIMIT_MS {
                continue;
            }
            grouped
                .entry(rec.thread_id)
                .or_default()
                .push((rec.started_ms, rec.task_id, rec.activity));
        }
        self.external_bg_cache
            .retain(|p, _| !p.starts_with(&dir) || live_paths.contains(p));
        grouped
            .into_iter()
            .map(|(thread_id, mut tasks)| {
                tasks.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                let started_ms = tasks[0].0;
                let mut labels: Vec<String> = Vec::new();
                for (_, _, label) in tasks {
                    if !labels.contains(&label) {
                        labels.push(label);
                    }
                }
                (thread_id, (started_ms, labels.join(" · ")))
            })
            .collect()
    }

    fn read_agy_subagent_cached(&mut self, path: &Path) -> Option<AgySubagentMeta> {
        let Some(stamp) = file_stamp(path) else {
            self.agy_subagent_cache.remove(path);
            return None;
        };
        if let Some((cached_stamp, cached)) = self.agy_subagent_cache.get(path) {
            if cached_stamp == &stamp {
                return Some(cached.clone());
            }
        }
        if stamp.len > 64 * 1024 {
            return None;
        }
        let bytes = fs::read(path).ok()?;
        let val: Value = serde_json::from_slice(&bytes).ok()?;
        let desc = val.get("subagentDescriptor");
        let parsed = AgySubagentMeta {
            type_name: desc
                .and_then(|d| d.get("typeName"))
                .and_then(Value::as_str)
                .and_then(flattened),
            role: desc
                .and_then(|d| d.get("role"))
                .and_then(Value::as_str)
                .and_then(flattened),
        };
        self.agy_subagent_cache
            .insert(path.to_path_buf(), (stamp, parsed.clone()));
        Some(parsed)
    }

    fn read_agy_swarm_cached(&mut self, path: &Path) -> Option<(FileStamp, Arc<AgySwarmManifest>)> {
        let Some(stamp) = file_stamp(path) else {
            self.agy_swarm_cache.remove(path);
            return None;
        };
        if let Some((cached_stamp, cached)) = self.agy_swarm_cache.get(path) {
            if cached_stamp == &stamp {
                return Some((stamp, Arc::clone(cached)));
            }
        }
        if stamp.len > 256 * 1024 {
            return None;
        }
        let bytes = fs::read(path).ok()?;
        let val: Value = serde_json::from_slice(&bytes).ok()?;
        let mut members = BTreeMap::new();
        if let Some(map) = val.get("members").and_then(Value::as_object) {
            for (name, item) in map {
                let Some(conv_id) = item
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                members.insert(
                    name.trim().to_string(),
                    AgySwarmMember {
                        conversation_id: conv_id.to_string(),
                        role: item
                            .get("role")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                        last_read_seq: item.get("last_read_seq").and_then(Value::as_i64).unwrap_or(0),
                        last_nudged_seq: item.get("last_nudged_seq").and_then(Value::as_i64).unwrap_or(0),
                        killed: item.get("killed").and_then(Value::as_bool).unwrap_or(false),
                    },
                );
            }
        }
        let manifest = Arc::new(AgySwarmManifest { members });
        self.agy_swarm_cache
            .insert(path.to_path_buf(), (stamp.clone(), Arc::clone(&manifest)));
        Some((stamp, manifest))
    }

    fn load_agy_db_snapshot(
        &mut self,
        root: &Path,
    ) -> Option<(Arc<AgyDbSnapshot>, u64, Option<Arc<AgyDbSnapshot>>)> {
        let db_path = root.join("conversation_summaries.db");
        let db_stamp = file_stamp(&db_path)?;
        let wal_stamp = file_stamp(&wal_path_for(&db_path));

        if let Some(cached) = self.agy_db_cache.as_mut() {
            if cached.db_path == db_path
                && sqlite_db_cache_valid(
                    &db_path,
                    &db_stamp,
                    wal_stamp.as_ref(),
                    &cached.db_stamp,
                    cached.wal_stamp.as_ref(),
                    cached.change_counter,
                    cached.wal_sig.as_ref(),
                    &mut cached.needs_post_tick_verify,
                )
            {
                return Some((Arc::clone(&cached.snapshot), cached.generation, None));
            }
        }
        let prev_snapshot = self
            .agy_db_cache
            .as_ref()
            .filter(|c| c.db_path == db_path)
            .map(|c| Arc::clone(&c.snapshot));
        let snapshot = Arc::new(Self::query_antigravity_db(&db_path)?);
        let change_counter = sqlite_change_counter(&db_path);
        let wal_sig = wal_stamp
            .as_ref()
            .filter(|w| w.len > 0)
            .and_then(|_| sqlite_wal_signature(&db_path));
        let needs_post_tick_verify = sqlite_needs_post_tick_verify(&db_stamp, wal_stamp.as_ref());
        self.agy_db_gen = self.agy_db_gen.wrapping_add(1).max(1);
        let generation = self.agy_db_gen;
        self.agy_db_cache = Some(AgyDbCache {
            db_path,
            db_stamp,
            wal_stamp,
            change_counter,
            wal_sig,
            needs_post_tick_verify,
            generation,
            snapshot: Arc::clone(&snapshot),
        });
        Some((snapshot, generation, prev_snapshot))
    }

    fn collect_agy_hot_roots(
        &self,
        db: &AgyDbSnapshot,
        changed_db_roots: &HashSet<String>,
        now_ms: i64,
    ) -> HashSet<String> {
        let mut hot = changed_db_roots.clone();
        if let Some(id) = &self.agy.state.shown_session_id {
            hot.insert(id.clone());
        }
        if let Some(p) = &self.agy.pending_open {
            hot.insert(p.id.clone());
        }
        if let Some(id) = &self.active_agy_assistant_id {
            hot.insert(id.clone());
        }
        for id in &self.agy_background_ids {
            hot.insert(id.clone());
        }
        for id in &self.agy.waiting {
            hot.insert(id.clone());
        }
        for id in &self.agy.state.waiting_unread_ids {
            hot.insert(id.clone());
        }
        for id in &self.agy_session_cache.delegating_ids {
            hot.insert(id.clone());
        }
        for task in &self.previous.unread {
            if task.platform == "antigravity" {
                hot.insert(task.id.clone());
                if let Some(pid) = &task.parent_id {
                    hot.insert(pid.clone());
                }
            }
        }
        for task in self.previous.running.iter().chain(&self.previous.background) {
            if task.platform == "antigravity" {
                hot.insert(task.id.clone());
            }
        }
        if let Some(held) = self.held.get("antigravity") {
            for ht in held.values() {
                hot.insert(ht.task.id.clone());
                if let Some(pid) = &ht.task.parent_id {
                    hot.insert(pid.clone());
                }
            }
        }
        let recency_window_ms = if self.foreground_platform.as_deref() == Some("antigravity") {
            STATUS_CHECK_WINDOW_MS
        } else {
            AGY_HOT_PBTXT_BG_WINDOW_MS
        };
        for id in &db.root_ids {
            if let Some(row) = db.raws.get(id) {
                if row.active_status
                    || row.not_fully_idle
                    || row
                        .last_modified_ms
                        .is_some_and(|m| now_ms.saturating_sub(m) < recency_window_ms)
                {
                    hot.insert(id.clone());
                }
            }
            if self
                .agy_session_cache
                .root_annotations
                .get(id)
                .and_then(|(ann, _)| ann.as_ref())
                .is_some_and(|a| a.marked_as_unread)
            {
                hot.insert(id.clone());
            }
            if self
                .agy_session_cache
                .root_swarms
                .get(id)
                .is_some_and(|(stamp, _)| now_ms.saturating_sub(stamp.modified_ms) < recency_window_ms)
            {
                hot.insert(id.clone());
            }
        }
        for raw_id in &db.active_raw_ids {
            let mut cur = raw_id.as_str();
            let mut depth = 0;
            while depth < 16 {
                let next = db
                    .raws
                    .get(cur)
                    .and_then(|r| r.parent_id.as_deref())
                    .or_else(|| db.extra_parents.get(cur).map(String::as_str))
                    .or_else(|| self.agy_session_cache.pbtxt_side_parents.get(cur).map(String::as_str))
                    .filter(|p| !p.is_empty());
                let Some(parent) = next else {
                    break;
                };
                if parent == cur {
                    break;
                }
                hot.insert(parent.to_string());
                cur = parent;
                depth += 1;
            }
        }
        hot
    }

    fn read_antigravity_sessions(
        &mut self,
        root: &Path,
        now_ms: i64,
        followed: &mut HashSet<PathBuf>,
    ) -> Option<(Arc<HashMap<String, AgySession>>, u64)> {
        let (db, db_gen, prev_db) = self.load_agy_db_snapshot(root)?;

        let full_init = !self.agy_session_cache.initialized || self.agy_session_cache.root != root;
        if full_init {
            self.agy_session_cache = AgySessionCache {
                root: root.to_path_buf(),
                db_generation: db_gen,
                initialized: true,
                sessions_generation: self.agy_session_cache.sessions_generation,
                ..AgySessionCache::default()
            };
        }
        let db_changed = full_init || self.agy_session_cache.db_generation != db_gen;
        self.agy_session_cache.db_generation = db_gen;

        let mut changed_db_roots: HashSet<String> = HashSet::new();
        if db_changed && !full_init {
            self.agy_session_cache
                .root_annotations
                .retain(|id, _| db.raws.contains_key(id));
            self.agy_session_cache
                .root_swarms
                .retain(|id, _| db.raws.contains_key(id));
            self.agy_session_cache
                .child_created_ms
                .retain(|id, _| db.raws.contains_key(id));
            for id in &db.root_ids {
                let changed = !self.agy_session_cache.root_annotations.contains_key(id)
                    || prev_db.as_ref().is_none_or(|prev| {
                        prev.raws.get(id) != db.raws.get(id)
                            || prev.archived_ids.contains(id) != db.archived_ids.contains(id)
                    });
                if changed {
                    changed_db_roots.insert(id.clone());
                }
            }
        }

        let check_all_roots = full_init || db.root_ids.len() <= AGY_SMALL_ROOT_SET_LIMIT;
        let hot_roots = if check_all_roots {
            HashSet::new()
        } else {
            self.collect_agy_hot_roots(&db, &changed_db_roots, now_ms)
        };

        let annotations = root.join("annotations");
        let annotations_dir_stamp = dir_stamp(&annotations);
        let annotations_dir_changed =
            !full_init && self.agy_session_cache.annotations_dir_stamp != annotations_dir_stamp;
        self.agy_session_cache.annotations_dir_stamp = annotations_dir_stamp;

        let mut pbtxt_check_ids: Vec<String> = Vec::new();
        if check_all_roots || annotations_dir_changed {
            pbtxt_check_ids.extend(db.root_ids.iter().cloned());
        } else {
            let mut cold_roots: Vec<&str> = Vec::new();
            for id in &db.root_ids {
                if hot_roots.contains(id) || !self.agy_session_cache.root_annotations.contains_key(id) {
                    pbtxt_check_ids.push(id.clone());
                } else if !db.archived_ids.contains(id) {
                    cold_roots.push(id.as_str());
                }
            }
            if !cold_roots.is_empty() {
                let agy_fg = self.foreground_platform.as_deref() == Some("antigravity");
                let batch = if agy_fg {
                    AGY_COLD_PBTXT_BATCH_FG
                } else {
                    AGY_COLD_PBTXT_BATCH_BG
                }
                .min(cold_roots.len());
                let start = self.agy_session_cache.cold_pbtxt_cursor % cold_roots.len();
                self.agy_session_cache.cold_pbtxt_cursor = (start + batch) % cold_roots.len();
                for offset in 0..batch {
                    pbtxt_check_ids.push(cold_roots[(start + offset) % cold_roots.len()].to_string());
                }
            }
        }

        let mut pbtxt_changed = false;
        let mut side_parents_dirty = full_init || db_changed;
        let mut changed_pbtxt_roots: HashSet<String> = HashSet::new();
        for id in &pbtxt_check_ids {
            let pbtxt = annotations.join(format!("{id}.pbtxt"));
            let (ann, stamp) = self.read_pbtxt_cached(&pbtxt);
            let changed = match self.agy_session_cache.root_annotations.get(id) {
                Some((prev_ann, prev_stamp)) => {
                    prev_stamp != &stamp || prev_ann.is_some() != ann.is_some()
                }
                None => true,
            };
            if changed {
                let prev_sides = self
                    .agy_session_cache
                    .root_annotations
                    .get(id)
                    .and_then(|(a, _)| a.as_ref())
                    .map(|a| a.side_question_cascade_ids.as_slice());
                let next_sides = ann.as_ref().map(|a| a.side_question_cascade_ids.as_slice());
                if prev_sides != next_sides {
                    side_parents_dirty = true;
                }
                self.agy_session_cache
                    .root_annotations
                    .insert(id.clone(), (ann, stamp));
                pbtxt_changed = true;
                changed_pbtxt_roots.insert(id.clone());
            }
        }

        if side_parents_dirty {
            let mut side_parents = HashMap::new();
            for id in &db.root_ids {
                if let Some((Some(ann), _)) = self.agy_session_cache.root_annotations.get(id) {
                    for side_id in &ann.side_question_cascade_ids {
                        if !db.extra_parents.contains_key(side_id) {
                            side_parents
                                .entry(side_id.clone())
                                .or_insert_with(|| id.clone());
                        }
                    }
                }
            }
            self.agy_session_cache.pbtxt_side_parents = side_parents;
        }

        fn extra_parent_of<'a>(
            db: &'a AgyDbSnapshot,
            pbtxt_sides: &'a HashMap<String, String>,
            id: &str,
        ) -> Option<&'a str> {
            db.extra_parents
                .get(id)
                .or_else(|| pbtxt_sides.get(id))
                .map(String::as_str)
        }

        let brain = root.join("brain");
        let mut side_candidates: Vec<String> = Vec::new();
        let mut seen_side: HashSet<&str> = HashSet::new();
        for id in db
            .extra_parents
            .keys()
            .chain(self.agy_session_cache.pbtxt_side_parents.keys())
        {
            if !db.raws.contains_key(id) && seen_side.insert(id.as_str()) {
                side_candidates.push(id.clone());
            }
        }
        let side_candidate_set: HashSet<&str> = side_candidates.iter().map(String::as_str).collect();
        let before_sides = self.agy_session_cache.side_sessions.len();
        self.agy_session_cache
            .side_sessions
            .retain(|id, _| side_candidate_set.contains(id.as_str()));
        let mut side_changed = self.agy_session_cache.side_sessions.len() != before_sides;

        let resolve_root_parent = |start_id: &str, pbtxt_sides: &HashMap<String, String>| -> Option<String> {
            let mut visited = HashSet::new();
            visited.insert(start_id.to_string());
            let mut current = start_id.to_string();
            for _ in 0..16 {
                let next = db
                    .raws
                    .get(&current)
                    .and_then(|r| r.parent_id.as_deref())
                    .or_else(|| extra_parent_of(&db, pbtxt_sides, &current))
                    .filter(|p| !p.is_empty());
                let Some(parent) = next else {
                    break;
                };
                if !visited.insert(parent.to_string()) {
                    break;
                }
                current = parent.to_string();
            }
            (current != start_id).then_some(current)
        };

        let check_all_sides = full_init || db_changed || db.root_ids.len() <= AGY_SMALL_ROOT_SET_LIMIT;
        let mut sides_to_check: Vec<(String, String)> = Vec::new();
        let mut cold_sides: Vec<(String, String)> = Vec::new();
        for side_id in &side_candidates {
            let Some(parent_id) =
                resolve_root_parent(side_id, &self.agy_session_cache.pbtxt_side_parents)
            else {
                if self
                    .agy_session_cache
                    .side_sessions
                    .remove(side_id)
                    .flatten()
                    .is_some()
                {
                    side_changed = true;
                }
                continue;
            };
            let Some(parent_row) = db.raws.get(&parent_id) else {
                if self
                    .agy_session_cache
                    .side_sessions
                    .remove(side_id)
                    .flatten()
                    .is_some()
                {
                    side_changed = true;
                }
                continue;
            };
            if parent_row.parent_id.is_some() || parent_row.nesting_depth != 0 {
                if self
                    .agy_session_cache
                    .side_sessions
                    .remove(side_id)
                    .flatten()
                    .is_some()
                {
                    side_changed = true;
                }
                continue;
            }
            let parent_archived = db.archived_ids.contains(&parent_id)
                || self
                    .agy_session_cache
                    .root_annotations
                    .get(&parent_id)
                    .and_then(|(a, _)| a.as_ref())
                    .is_some_and(|a| a.archived);
            if parent_archived {
                if self
                    .agy_session_cache
                    .side_sessions
                    .insert(side_id.clone(), None)
                    .flatten()
                    .is_some()
                {
                    side_changed = true;
                }
                continue;
            }
            let is_hot_side = check_all_sides
                || hot_roots.contains(&parent_id)
                || changed_pbtxt_roots.contains(&parent_id)
                || !self.agy_session_cache.side_sessions.contains_key(side_id)
                || self
                    .agy_session_cache
                    .side_sessions
                    .get(side_id)
                    .and_then(Option::as_ref)
                    .is_some_and(|s| {
                        s.active_status
                            || s.not_fully_idle
                            || s.last_modified_ms
                                .is_some_and(|m| now_ms.saturating_sub(m) < STATUS_CHECK_WINDOW_MS)
                    });
            if is_hot_side {
                sides_to_check.push((side_id.clone(), parent_id));
            } else {
                cold_sides.push((side_id.clone(), parent_id));
            }
        }
        if !cold_sides.is_empty() {
            self.agy_session_cache.cold_side_tick =
                self.agy_session_cache.cold_side_tick.wrapping_add(1);
            if self.agy_session_cache.cold_side_tick % AGY_COLD_STRIDE_BG == 0 {
                cold_sides.sort_by(|a, b| a.0.cmp(&b.0));
                let start = self.agy_session_cache.cold_side_cursor % cold_sides.len();
                self.agy_session_cache.cold_side_cursor = (start + 1) % cold_sides.len();
                sides_to_check.push(cold_sides[start].clone());
            }
        }

        for (side_id, parent_id) in sides_to_check {
            let Some(parent_row) = db.raws.get(&parent_id) else {
                continue;
            };
            let parent_ann = self
                .agy_session_cache
                .root_annotations
                .get(&parent_id)
                .and_then(|(a, _)| a.as_ref().map(Arc::clone));
            let side_pbtxt = annotations.join(format!("{side_id}.pbtxt"));
            let (side_ann, side_pbtxt_stamp) = self.read_pbtxt_cached(&side_pbtxt);
            let side_archived = db.archived_ids.contains(&side_id)
                || side_ann.as_ref().is_some_and(|a| a.archived);
            if side_archived {
                if self
                    .agy_session_cache
                    .side_sessions
                    .insert(side_id, None)
                    .flatten()
                    .is_some()
                {
                    side_changed = true;
                }
                continue;
            }

            let transcript = agy_transcript(&brain, &side_id);
            let transcript_stamp = file_stamp(&transcript).filter(|s| s.len > 0);
            let step_summary = self.read_agy_step_summary(root, &side_id);
            let (has_running_steps, last_step_status, db_mtime_ms) =
                step_summary.unwrap_or((false, None, None));
            let is_latest_step_active = matches!(last_step_status, Some(1 | 2 | 9));
            let is_last_step_cancelled = matches!(last_step_status, Some(6 | 12));
            if transcript_stamp.is_none() && !is_latest_step_active && !has_running_steps {
                if self
                    .agy_session_cache
                    .side_sessions
                    .insert(side_id, None)
                    .flatten()
                    .is_some()
                {
                    side_changed = true;
                }
                continue;
            }

            let unchanged = !db_changed
                && !changed_pbtxt_roots.contains(&parent_id)
                && self
                    .agy_session_cache
                    .side_sessions
                    .get(&side_id)
                    .and_then(Option::as_ref)
                    .is_some_and(|c| {
                        c.parent_id == parent_id
                            && c.transcript_stamp == transcript_stamp
                            && c.side_pbtxt_stamp == side_pbtxt_stamp
                            && c.step_summary == step_summary
                            && c.killed == parent_row.killed
                    });
            if unchanged {
                if transcript_stamp.is_some() {
                    followed.insert(transcript);
                }
                continue;
            }

            let (turn_last_ms, turn_prompt_ms, turn_prompt_step, has_pending_model_turn) =
                if let Some(stamp) = &transcript_stamp {
                    followed.insert(transcript.clone());
                    let turn = self.agy_turn(&transcript, stamp.len);
                    (
                        turn.last_ms,
                        turn.prompt_ms,
                        turn.prompt_step_index,
                        turn.has_pending_model_turn,
                    )
                } else {
                    (None, None, None, false)
                };
            let raw_side_title = side_ann
                .as_ref()
                .and_then(|a| a.title.clone())
                .or_else(|| {
                    parent_ann
                        .as_ref()
                        .and_then(|a| a.side_question_titles.get(&side_id).cloned())
                });
            let parent_title = parent_ann
                .as_ref()
                .and_then(|a| a.title.clone())
                .or_else(|| parent_row.title.clone());
            let title = format_side_question_title(raw_side_title.as_deref(), parent_title.as_deref());
            let last_modified_ms = turn_last_ms
                .or_else(|| transcript_stamp.as_ref().map(|s| s.modified_ms).filter(|&m| m > 0))
                .or(db_mtime_ms);
            let active_status = !is_last_step_cancelled && (is_latest_step_active || has_pending_model_turn);
            self.agy_session_cache.side_sessions.insert(
                side_id.clone(),
                Some(CachedSideBase {
                    id: side_id,
                    parent_id,
                    title,
                    workspace_path: parent_row.workspace_path.clone(),
                    last_modified_ms,
                    last_user_input_ms: turn_prompt_ms,
                    last_user_input_step_index: turn_prompt_step,
                    killed: parent_row.killed,
                    active_status,
                    not_fully_idle: active_status || has_running_steps,
                    transcript_path: transcript,
                    transcript_stamp,
                    side_pbtxt_stamp,
                    step_summary,
                }),
            );
            side_changed = true;
        }
        // Keep cached side transcripts registered in `followed` so `agy_turns` stays warm.
        for side in self.agy_session_cache.side_sessions.values().flatten() {
            if side.transcript_stamp.is_some() {
                followed.insert(side.transcript_path.clone());
            }
        }

        let mut swarm_check_ids: Vec<String> = Vec::new();
        if check_all_roots {
            for id in &db.eligible_root_ids {
                if !self.agy_session_cache.pbtxt_side_parents.contains_key(id) {
                    swarm_check_ids.push(id.clone());
                }
            }
        } else {
            let mut active_child_parents: HashSet<&str> = HashSet::new();
            for raw_id in &db.active_raw_ids {
                let mut cur = raw_id.as_str();
                for _ in 0..16 {
                    let next = db
                        .raws
                        .get(cur)
                        .and_then(|r| r.parent_id.as_deref())
                        .or_else(|| extra_parent_of(&db, &self.agy_session_cache.pbtxt_side_parents, cur))
                        .filter(|p| !p.is_empty());
                    let Some(parent) = next else { break };
                    if parent == cur {
                        break;
                    }
                    active_child_parents.insert(parent);
                    cur = parent;
                }
            }
            let mut dormant_swarms: Vec<String> = Vec::new();
            for id in &db.eligible_root_ids {
                if self.agy_session_cache.pbtxt_side_parents.contains_key(id) {
                    continue;
                }
                let has_known_swarm = self.agy_session_cache.root_swarms.contains_key(id);
                let wants_hot_swarm = changed_db_roots.contains(id)
                    || active_child_parents.contains(id.as_str())
                    || db.raws.get(id).is_some_and(|r| r.active_status)
                    || (has_known_swarm && hot_roots.contains(id));
                if wants_hot_swarm {
                    swarm_check_ids.push(id.clone());
                } else if has_known_swarm {
                    dormant_swarms.push(id.clone());
                }
            }
            self.agy_session_cache.cold_swarm_tick =
                self.agy_session_cache.cold_swarm_tick.wrapping_add(1);
            if !dormant_swarms.is_empty() && self.agy_session_cache.cold_swarm_tick % 4 == 0 {
                let idx = self.agy_session_cache.cold_swarm_cursor % dormant_swarms.len();
                self.agy_session_cache.cold_swarm_cursor = (idx + 1) % dormant_swarms.len();
                swarm_check_ids.push(dormant_swarms[idx].clone());
            }
        }

        let mut swarm_changed = false;
        for id in &swarm_check_ids {
            let members_path = brain.join(id).join(".system_generated/swarm/members.json");
            match self.read_agy_swarm_cached(&members_path) {
                Some((stamp, manifest)) => {
                    let changed = self
                        .agy_session_cache
                        .root_swarms
                        .get(id)
                        .is_none_or(|(prev_stamp, _)| prev_stamp != &stamp);
                    if changed {
                        self.agy_session_cache
                            .root_swarms
                            .insert(id.clone(), (stamp, manifest));
                        swarm_changed = true;
                    }
                }
                None => {
                    if self.agy_session_cache.root_swarms.remove(id).is_some() {
                        swarm_changed = true;
                    }
                }
            }
        }

        let quiet_expired = self
            .agy_session_cache
            .next_quiet_expiry_ms
            .is_some_and(|exp| now_ms >= exp);

        let mut active_descendant_ids: HashMap<String, HashSet<String>> = HashMap::new();
        let mut active_children: HashMap<String, Vec<ActiveChild>> = HashMap::new();
        let mut delegation_started: HashMap<String, i64> = HashMap::new();
        let mut next_quiet_expiry: Option<i64> = None;

        for raw_id in &db.active_raw_ids {
            let Some(row) = db.raws.get(raw_id) else {
                continue;
            };
            if row.parent_id.is_none()
                && extra_parent_of(&db, &self.agy_session_cache.pbtxt_side_parents, &row.id).is_none()
            {
                continue;
            }
            let mut ancestors = Vec::new();
            let mut visited = HashSet::new();
            visited.insert(row.id.clone());
            let mut current = row.id.as_str();
            for _ in 0..16 {
                let next = db
                    .raws
                    .get(current)
                    .and_then(|r| r.parent_id.as_deref())
                    .or_else(|| extra_parent_of(&db, &self.agy_session_cache.pbtxt_side_parents, current))
                    .filter(|p| !p.is_empty());
                let Some(parent) = next else {
                    break;
                };
                if !visited.insert(parent.to_string()) {
                    break;
                }
                ancestors.push(parent.to_string());
                if self
                    .agy_session_cache
                    .side_sessions
                    .get(parent)
                    .is_some_and(Option::is_some)
                {
                    break;
                }
                current = ancestors.last().map(String::as_str).unwrap_or("");
            }
            let Some(root_id) = ancestors.last().cloned() else {
                continue;
            };
            if root_id == row.id {
                continue;
            }
            let intermediate = &ancestors[..ancestors.len() - 1];
            if intermediate.iter().any(|anc_id| {
                db.raws.get(anc_id).is_some_and(|anc| {
                    anc.killed || anc.agent_name.as_deref().is_some_and(is_auxiliary_agy_agent)
                })
            }) {
                continue;
            }
            let mut in_swarm = false;
            if let Some((_, swarm)) = self.agy_session_cache.root_swarms.get(&root_id) {
                let mut blocked_by_swarm = false;
                for (name, m) in &swarm.members {
                    if m.conversation_id == row.id || intermediate.contains(&m.conversation_id) {
                        in_swarm = true;
                        if m.killed || m.role == "coordinator" || is_auxiliary_agy_agent(name) {
                            blocked_by_swarm = true;
                            break;
                        }
                    }
                }
                if blocked_by_swarm {
                    continue;
                }
            }

            // Swarm members do not display transcript activity or subagent metadata; if the DB row's
            // `last_modified_ms` is already within `QUIET_LIMIT_MS`, skip redundant file stats.
            let db_mod_ms = row.last_modified_ms.unwrap_or(0);
            let skip_swarm_child_io =
                in_swarm && db_mod_ms > 0 && now_ms - db_mod_ms < QUIET_LIMIT_MS;
            let (child_transcript, child_stamp) = if skip_swarm_child_io {
                (PathBuf::new(), None)
            } else {
                let p = agy_transcript(&brain, &row.id);
                let s = file_stamp(&p);
                (p, s)
            };
            let child_latest_ms = db_mod_ms.max(child_stamp.as_ref().map_or(0, |s| s.modified_ms));
            if child_latest_ms > 0 {
                if now_ms - child_latest_ms >= QUIET_LIMIT_MS {
                    continue;
                }
                let exp = child_latest_ms.saturating_add(QUIET_LIMIT_MS);
                next_quiet_expiry = Some(next_quiet_expiry.map_or(exp, |cur| cur.min(exp)));
            }

            let desc_set = active_descendant_ids.entry(root_id.clone()).or_default();
            desc_set.insert(row.id.clone());
            for anc_id in intermediate {
                desc_set.insert(anc_id.clone());
            }

            let started_opt = row
                .last_user_input_ms
                .or_else(|| {
                    if let Some(&cached) = self.agy_session_cache.child_created_ms.get(&row.id) {
                        return cached;
                    }
                    let created = is_safe_agy_id(&row.id)
                        .then(|| root.join("conversations").join(format!("{}.db", row.id)))
                        .and_then(|p| fs::metadata(p).ok())
                        .and_then(|m| m.created().ok())
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .filter(|&ms| ms > 0);
                    self.agy_session_cache
                        .child_created_ms
                        .insert(row.id.clone(), created);
                    created
                })
                .or(row.last_modified_ms);
            if let Some(started) = started_opt {
                let entry = delegation_started.entry(root_id.clone()).or_insert(started);
                *entry = (*entry).min(started);
            }

            let (child_activity, meta) = if in_swarm {
                (None, AgySubagentMeta::default())
            } else {
                let act = child_stamp.as_ref().and_then(|stamp| {
                    followed.insert(child_transcript.clone());
                    self.agy_turn(&child_transcript, stamp.len).activity()
                });
                let direct_parent = ancestors.first().map(String::as_str).unwrap_or(root_id.as_str());
                let m = is_safe_agy_id(&row.id)
                    .then(|| {
                        let primary = brain
                            .join(direct_parent)
                            .join(".system_generated/subagents")
                            .join(format!("{}.json", row.id));
                        self.read_agy_subagent_cached(&primary).or_else(|| {
                            if direct_parent == root_id {
                                None
                            } else {
                                let fallback = brain
                                    .join(&root_id)
                                    .join(".system_generated/subagents")
                                    .join(format!("{}.json", row.id));
                                self.read_agy_subagent_cached(&fallback)
                            }
                        })
                    })
                    .flatten()
                    .unwrap_or_default();
                (act, m)
            };

            active_children.entry(root_id).or_default().push(ActiveChild {
                id: row.id.clone(),
                ancestors,
                agent_name: row.agent_name.clone(),
                title: row.title.clone(),
                meta,
                activity: child_activity,
            });
        }

        let mut must_rebuild =
            full_init || db_changed || pbtxt_changed || swarm_changed || side_changed || quiet_expired;

        if !must_rebuild && (!active_children.is_empty() || !self.agy_session_cache.delegating_ids.is_empty()) {
            let mut check_ids: HashSet<&str> = self
                .agy_session_cache
                .delegating_ids
                .iter()
                .map(String::as_str)
                .collect();
            for id in active_children.keys().chain(active_descendant_ids.keys()) {
                check_ids.insert(id.as_str());
            }
            let empty_children: Vec<ActiveChild> = Vec::new();
            let empty_desc: HashSet<String> = HashSet::new();
            for id in check_ids {
                let Some(prev_session) = self.agy_session_cache.sessions.get(id) else {
                    must_rebuild = true;
                    break;
                };
                let children = active_children.get(id).unwrap_or(&empty_children);
                let desc_ids = active_descendant_ids.get(id).unwrap_or(&empty_desc);
                let swarm = if prev_session.parent_conversation_id.is_none() {
                    self.agy_session_cache.root_swarms.get(id)
                } else {
                    None
                };
                let (has_del, del_act) = compute_agy_delegation(
                    prev_session.last_modified_ms,
                    children,
                    desc_ids,
                    swarm,
                    &db.raws,
                    now_ms,
                    &mut next_quiet_expiry,
                );
                let del_started = delegation_started.get(id).copied();
                if prev_session.has_active_delegation != has_del
                    || prev_session.delegation_activity != del_act
                    || prev_session.delegation_started_ms != del_started
                {
                    must_rebuild = true;
                    break;
                }
            }
        }

        if !must_rebuild {
            if let Some(exp) = next_quiet_expiry {
                self.agy_session_cache.next_quiet_expiry_ms = Some(
                    self.agy_session_cache
                        .next_quiet_expiry_ms
                        .map_or(exp, |cur| cur.min(exp)),
                );
            }
            return Some((
                Arc::clone(&self.agy_session_cache.sessions),
                self.agy_session_cache.sessions_generation,
            ));
        }

        let mut sessions = HashMap::with_capacity(
            db.eligible_root_ids.len() + self.agy_session_cache.side_sessions.len(),
        );
        let mut new_delegating_ids = HashSet::new();
        let empty_children: Vec<ActiveChild> = Vec::new();
        let empty_desc: HashSet<String> = HashSet::new();

        for id in &db.eligible_root_ids {
            if self.agy_session_cache.pbtxt_side_parents.contains_key(id) {
                continue;
            }
            let Some(row) = db.raws.get(id) else {
                continue;
            };
            let (annotation, annotation_stamp) = self
                .agy_session_cache
                .root_annotations
                .get(id)
                .map(|(a, s)| (a.as_ref(), s.as_ref()))
                .unwrap_or((None, None));
            let children = active_children.get(id).unwrap_or(&empty_children);
            let desc_ids = active_descendant_ids.get(id).unwrap_or(&empty_desc);
            let swarm = self.agy_session_cache.root_swarms.get(id);
            let (has_active_delegation, delegation_activity) = compute_agy_delegation(
                row.last_modified_ms,
                children,
                desc_ids,
                swarm,
                &db.raws,
                now_ms,
                &mut next_quiet_expiry,
            );
            if has_active_delegation {
                new_delegating_ids.insert(id.clone());
            }
            sessions.insert(
                row.id.clone(),
                AgySession {
                    id: row.id.clone(),
                    parent_conversation_id: None,
                    title: annotation.and_then(|a| a.title.clone()).or_else(|| row.title.clone()),
                    preview: row.preview.clone(),
                    workspace_path: row.workspace_path.clone(),
                    last_modified_ms: row.last_modified_ms,
                    last_modified_s: row.last_modified_ms.map_or(0, |m| m.div_euclid(1000)),
                    last_user_input_ms: row.last_user_input_ms,
                    last_user_input_step_index: row.last_user_input_step_index,
                    last_user_view_ms: annotation.and_then(|a| a.last_user_view_ms),
                    last_user_view_s: annotation.and_then(|a| a.last_user_view_s),
                    annotation_modified_ms: annotation_stamp.map(|s| s.modified_ms),
                    has_annotation: annotation.is_some(),
                    marked_as_unread: annotation.is_some_and(|a| a.marked_as_unread),
                    archived: db.archived_ids.contains(&row.id) || annotation.is_some_and(|a| a.archived),
                    killed: row.killed,
                    active_status: row.active_status,
                    not_fully_idle: row.not_fully_idle,
                    has_active_delegation,
                    delegation_activity,
                    delegation_started_ms: delegation_started.get(&row.id).copied(),
                },
            );
        }

        for side in self.agy_session_cache.side_sessions.values().flatten() {
            let children = active_children.get(&side.id).unwrap_or(&empty_children);
            let (has_active_delegation, delegation_activity) = compute_agy_delegation(
                side.last_modified_ms,
                children,
                &empty_desc,
                None,
                &db.raws,
                now_ms,
                &mut next_quiet_expiry,
            );
            let last_modified_s = side.last_modified_ms.map_or(0, |m| m.div_euclid(1000));
            if !(last_modified_s > 0 || side.active_status || side.not_fully_idle || has_active_delegation) {
                continue;
            }
            if has_active_delegation {
                new_delegating_ids.insert(side.id.clone());
            }
            let (parent_ann, parent_ann_stamp) = self
                .agy_session_cache
                .root_annotations
                .get(&side.parent_id)
                .map(|(a, s)| (a.as_ref(), s.as_ref()))
                .unwrap_or((None, None));
            sessions.insert(
                side.id.clone(),
                AgySession {
                    id: side.id.clone(),
                    parent_conversation_id: Some(side.parent_id.clone()),
                    title: Some(side.title.clone()),
                    preview: None,
                    workspace_path: side.workspace_path.clone(),
                    last_modified_ms: side.last_modified_ms,
                    last_modified_s,
                    last_user_input_ms: side.last_user_input_ms,
                    last_user_input_step_index: side.last_user_input_step_index,
                    last_user_view_ms: parent_ann.and_then(|a| a.last_user_view_ms),
                    last_user_view_s: parent_ann.and_then(|a| a.last_user_view_s),
                    annotation_modified_ms: parent_ann_stamp.map(|s| s.modified_ms),
                    has_annotation: parent_ann.is_some(),
                    marked_as_unread: false,
                    archived: false,
                    killed: side.killed,
                    active_status: side.active_status,
                    not_fully_idle: side.not_fully_idle,
                    has_active_delegation,
                    delegation_activity,
                    delegation_started_ms: delegation_started.get(&side.id).copied(),
                },
            );
        }

        let shared = Arc::new(sessions);
        self.agy_session_cache.sessions = Arc::clone(&shared);
        self.agy_session_cache.sessions_generation =
            self.agy_session_cache.sessions_generation.wrapping_add(1).max(1);
        self.agy_session_cache.next_quiet_expiry_ms = next_quiet_expiry;
        self.agy_session_cache.delegating_ids = new_delegating_ids;
        Some((shared, self.agy_session_cache.sessions_generation))
    }

    fn query_antigravity_db(db_path: &Path) -> Option<AgyDbSnapshot> {
        let conn = open_sqlite_readonly(db_path)?;
        let columns = column_names(&conn, "conversation_summaries");
        if !columns.contains("conversation_id") {
            return None;
        }
        let col = |name: &str| if columns.contains(name) { name.to_string() } else { "NULL".to_string() };

        let mut archived_ids = HashSet::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT DISTINCT conversation_id FROM conversations_fts WHERE archived != 0")
        {
            if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
                archived_ids.extend(rows.flatten());
            }
        }

        let mut extra_parents: HashMap<String, String> = HashMap::new();
        let parent_cols = column_names(&conn, "conversation_parents");
        if parent_cols.contains("conversation_id") && parent_cols.contains("parent_id") {
            if let Ok(mut stmt) =
                conn.prepare("SELECT conversation_id, parent_id FROM conversation_parents")
            {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                }) {
                    for (child_id, parent_id) in rows.flatten() {
                        let Some(child_id) = child_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
                            continue;
                        };
                        let Some(parent_id) = parent_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
                            continue;
                        };
                        extra_parents.insert(child_id, parent_id);
                    }
                }
            }
        }

        let sql = format!(
            "SELECT conversation_id, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM conversation_summaries",
            col("title"),
            col("preview"),
            col("step_count"),
            col("last_modified_time"),
            col("last_user_input_time"),
            col("workspace_uris"),
            col("status"),
            col("agent_name"),
            col("parent_conversation_id"),
            col("nesting_depth"),
            col("not_fully_idle"),
            col("killed"),
            col("last_user_input_step_index"),
        );
        let mut stmt = conn.prepare(&sql).ok()?;
        let rows = stmt
            .query_map([], |row| {
                let text = |i: usize| -> Option<String> {
                    row.get::<_, Option<String>>(i)
                        .ok()
                        .flatten()
                        .or_else(|| row.get::<_, Option<i64>>(i).ok().flatten().map(|v| v.to_string()))
                };
                let int = |i: usize| -> i64 {
                    row.get::<_, Option<i64>>(i)
                        .ok()
                        .flatten()
                        .or_else(|| text(i).and_then(|t| t.trim().parse().ok()))
                        .unwrap_or(0)
                };
                let status = text(7).unwrap_or_default();
                let raw_input_step = int(13);
                Ok(AgyDbRow {
                    id: row.get(0)?,
                    title: text(1).as_deref().and_then(flattened),
                    preview: text(2),
                    step_count: int(3),
                    last_modified_ms: text(4).as_deref().and_then(parse_timestamp_ms),
                    last_user_input_ms: text(5).as_deref().and_then(parse_timestamp_ms),
                    last_user_input_step_index: (raw_input_step > 0).then_some(raw_input_step),
                    workspace_path: text(6).as_deref().and_then(parse_first_workspace_uri),
                    active_status: matches!(
                        status.trim(),
                        "CASCADE_RUN_STATUS_RUNNING" | "CASCADE_RUN_STATUS_BUSY" | "CASCADE_RUN_STATUS_CANCELING"
                    ),
                    agent_name: text(8).as_deref().and_then(flattened),
                    parent_id: text(9).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
                    nesting_depth: int(10),
                    not_fully_idle: int(11) != 0,
                    killed: int(12) != 0,
                })
            })
            .ok()?;
        let raws: BTreeMap<String, AgyDbRow> = rows.flatten().map(|r| (r.id.clone(), r)).collect();
        let mut root_ids = Vec::new();
        let mut eligible_root_ids = Vec::new();
        let mut active_raw_ids = Vec::new();
        for row in raws.values() {
            if !row.killed
                && (row.active_status || row.not_fully_idle)
                && !row.agent_name.as_deref().is_some_and(is_auxiliary_agy_agent)
            {
                active_raw_ids.push(row.id.clone());
            }
            if row.parent_id.is_none() && !extra_parents.contains_key(&row.id) && row.nesting_depth == 0 {
                root_ids.push(row.id.clone());
                if row.step_count > 0 || row.active_status || row.not_fully_idle {
                    eligible_root_ids.push(row.id.clone());
                }
            }
        }
        Some(AgyDbSnapshot {
            archived_ids,
            extra_parents,
            raws,
            root_ids,
            eligible_root_ids,
            active_raw_ids,
        })
    }

    // -- Codex ---------------------------------------------------------------

    fn cached_newest_codex_state_db(&mut self, root: &Path, now_ms: i64) -> Option<(PathBuf, FileStamp)> {
        if let Some((cached_root, checked_at_ms, cached_dir_stamp, cached_db)) =
            &self.codex_state_db_cache
        {
            if cached_root == root {
                let within_ttl =
                    now_ms >= *checked_at_ms && now_ms - *checked_at_ms < CODEX_DIR_AND_AUTH_TTL_MS;
                if let Some(db) = cached_db {
                    if let Some(db_stamp) = file_stamp_if_file(db) {
                        if within_ttl {
                            return Some((db.clone(), db_stamp));
                        }
                        if dir_stamp(root).as_ref() == cached_dir_stamp.as_ref() {
                            let db_clone = db.clone();
                            if let Some((_, ts, _, _)) = &mut self.codex_state_db_cache {
                                *ts = now_ms;
                            }
                            return Some((db_clone, db_stamp));
                        }
                    }
                } else if within_ttl && dir_stamp(root).as_ref() == cached_dir_stamp.as_ref() {
                    return None;
                }
            }
        }
        let root_stamp = dir_stamp(root)?;
        let found = newest_codex_state_db(root);
        let found_with_stamp = found
            .as_ref()
            .and_then(|p| file_stamp_if_file(p).map(|s| (p.clone(), s)));
        self.codex_state_db_cache = Some((
            root.to_path_buf(),
            now_ms,
            Some(root_stamp),
            found_with_stamp.as_ref().map(|(p, _)| p.clone()),
        ));
        found_with_stamp
    }

    fn collect_codex(&mut self, root: &Path, now_ms: i64) -> Option<(Vec<DesktopUnreadTask>, Vec<DesktopRunningTask>)> {
        let (db_path, db_stamp) = self.cached_newest_codex_state_db(root, now_ms)?;
        let (legacy_unread_ids, legacy_unread_gen) = self.read_codex_unread_ids(root, now_ms);
        let wal_stamp = file_stamp(&wal_path_for(&db_path));

        let mut db_changed = false;
        let (unread_ids, threads) = if let Some(cached) = self.codex_db_cache.as_mut() {
            if cached.db_path == db_path
                && cached.legacy_unread_gen == legacy_unread_gen
                && sqlite_db_cache_valid(
                    &db_path,
                    &db_stamp,
                    wal_stamp.as_ref(),
                    &cached.db_stamp,
                    cached.wal_stamp.as_ref(),
                    cached.change_counter,
                    cached.wal_sig.as_ref(),
                    &mut cached.needs_post_tick_verify,
                )
            {
                (Arc::clone(&cached.unread_ids), Arc::clone(&cached.threads))
            } else {
                db_changed = true;
                let loaded = Self::query_codex_db(&db_path, &legacy_unread_ids, now_ms)?;
                let change_counter = sqlite_change_counter(&db_path);
                let wal_sig = wal_stamp
                    .as_ref()
                    .filter(|w| w.len > 0)
                    .and_then(|_| sqlite_wal_signature(&db_path));
                let needs_post_tick_verify =
                    sqlite_needs_post_tick_verify(&db_stamp, wal_stamp.as_ref());
                let unread_arc = Arc::new(loaded.0);
                let threads_arc = Arc::new(loaded.1);
                self.codex_db_cache = Some(CodexDbCache {
                    db_path,
                    db_stamp,
                    wal_stamp,
                    change_counter,
                    wal_sig,
                    needs_post_tick_verify,
                    legacy_unread_gen,
                    unread_ids: Arc::clone(&unread_arc),
                    threads: Arc::clone(&threads_arc),
                });
                (unread_arc, threads_arc)
            }
        } else {
            db_changed = true;
            let loaded = Self::query_codex_db(&db_path, &legacy_unread_ids, now_ms)?;
            let change_counter = sqlite_change_counter(&db_path);
            let wal_sig = wal_stamp
                .as_ref()
                .filter(|w| w.len > 0)
                .and_then(|_| sqlite_wal_signature(&db_path));
            let needs_post_tick_verify =
                sqlite_needs_post_tick_verify(&db_stamp, wal_stamp.as_ref());
            let unread_arc = Arc::new(loaded.0);
            let threads_arc = Arc::new(loaded.1);
            self.codex_db_cache = Some(CodexDbCache {
                db_path,
                db_stamp,
                wal_stamp,
                change_counter,
                wal_sig,
                needs_post_tick_verify,
                legacy_unread_gen,
                unread_ids: Arc::clone(&unread_arc),
                threads: Arc::clone(&threads_arc),
            });
            (unread_arc, threads_arc)
        };

        let check_all_rollouts = db_changed || threads.len() <= CODEX_SMALL_THREAD_SET_LIMIT;
        let mut cold_indices: Vec<usize> = Vec::new();
        let mut should_stat: Vec<bool> = vec![true; threads.len()];
        if !check_all_rollouts {
            for (idx, thread) in threads.iter().enumerate() {
                let Some(path) = thread.rollout_path.as_deref().map(Path::new) else {
                    should_stat[idx] = false;
                    continue;
                };
                let existing_unread = unread_ids.contains(&thread.id)
                    && self
                        .codex_rollout_stamps
                        .get(path)
                        .is_some_and(Option::is_some);
                let is_hot = existing_unread
                    || now_ms.saturating_sub(thread.updated_at_ms) < CODEX_HOT_ROLLOUT_WINDOW_MS
                    || !self.codex_rollout_stamps.contains_key(path)
                    || self.codex_turns.get(path).is_some_and(|p| {
                        p.state.running
                            || p.state
                                .last_event_ms
                                .is_some_and(|m| now_ms.saturating_sub(m) < CODEX_HOT_ROLLOUT_WINDOW_MS)
                    });
                if !is_hot {
                    should_stat[idx] = false;
                    cold_indices.push(idx);
                }
            }
            if !cold_indices.is_empty() {
                self.codex_cold_rollout_tick = self.codex_cold_rollout_tick.wrapping_add(1);
                if self.codex_cold_rollout_tick % CODEX_COLD_ROLLOUT_STRIDE == 0 {
                    let pick = self.codex_cold_rollout_cursor % cold_indices.len();
                    self.codex_cold_rollout_cursor = (pick + 1) % cold_indices.len();
                    should_stat[cold_indices[pick]] = true;
                }
            }
        }

        let mut running = Vec::new();
        let mut unread = Vec::new();
        let mut followed: HashSet<&Path> = HashSet::with_capacity(threads.len());
        let mut known_rollouts: HashSet<&Path> = HashSet::with_capacity(threads.len());
        for (idx, thread) in threads.iter().enumerate() {
            let rollout = thread.rollout_path.as_deref().map(Path::new);
            if let Some(path) = rollout {
                known_rollouts.insert(path);
            }
            let stamp = match rollout {
                Some(path) if should_stat[idx] => {
                    let s = file_stamp(path);
                    self.codex_rollout_stamps.insert(path.to_path_buf(), s.clone());
                    s
                }
                Some(path) => self.codex_rollout_stamps.get(path).cloned().flatten(),
                None => None,
            };
            if let (Some(path), Some(stamp)) = (rollout, &stamp) {
                followed.insert(path);
                let (is_running, started_at_ms, activity, last_event_ms) = {
                    let state = self.codex_turn_state(path, stamp.len);
                    (
                        state.running,
                        state.started_at_ms,
                        state.activity.clone(),
                        state.last_event_ms,
                    )
                };
                let last_activity = stamp.modified_ms.max(last_event_ms.unwrap_or(0));
                if is_running && now_ms - last_activity < QUIET_LIMIT_MS {
                    let workspace_label = thread.cwd.as_deref().and_then(workspace_basename).map(str::to_string);
                    let title = session_title(thread.title.as_deref(), None, "Codex 会话");
                    running.push(DesktopRunningTask {
                        id: thread.id.clone(),
                        platform: "codex".into(),
                        title,
                        workspace_path: thread.cwd.clone(),
                        workspace_label,
                        started_at_ms: started_at_ms.unwrap_or(thread.updated_at_ms),
                        current_step: activity,
                        is_background: false,
                        blocks_completion: true,
                    });
                    continue;
                }
            }
            if !unread_ids.contains(&thread.id) {
                continue;
            }
            let (duration_ms, prompt, reply) = match (rollout, &stamp) {
                (Some(path), Some(stamp)) => {
                    let p = self.codex_preview(path, stamp);
                    (p.duration_ms, p.prompt.clone(), p.reply.clone())
                }
                _ => (None, None, None),
            };
            let workspace_label = thread.cwd.as_deref().and_then(workspace_basename).map(str::to_string);
            let title = session_title(thread.title.as_deref(), None, "Codex 会话");
            unread.push(DesktopUnreadTask {
                id: thread.id.clone(),
                platform: "codex".into(),
                title,
                workspace_path: thread.cwd.clone(),
                workspace_label,
                completed_at_ms: thread.updated_at_ms,
                turn_duration_ms: duration_ms,
                last_user_prompt: prompt,
                last_reply_preview: reply,
                parent_id: None,
            });
        }
        self.codex_turns.retain(|path, _| followed.contains(path.as_path()));
        self.codex_previews.retain(|path, _| followed.contains(path.as_path()));
        self.codex_rollout_stamps
            .retain(|path, _| known_rollouts.contains(path.as_path()));
        Some((unread, running))
    }

    fn query_codex_db(
        db_path: &Path,
        legacy_unread_ids: &HashSet<String>,
        now_ms: i64,
    ) -> Option<(HashSet<String>, Vec<CodexThread>)> {
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
        let unread_ids = codex_db_unread_ids(&conn).unwrap_or_else(|| legacy_unread_ids.clone());
        let columns = column_names(&conn, "threads");
        if !columns.contains("id") {
            return None;
        }
        let col = |name: &str| if columns.contains(name) { name.to_string() } else { "NULL".to_string() };
        let updated = format!("COALESCE({}, {} * 1000)", col("updated_at_ms"), col("updated_at"));
        let select = format!(
            "SELECT id, {}, {}, {}, {}, {updated} FROM threads \
             WHERE COALESCE(archived, 0) = 0 AND COALESCE(source, '') NOT LIKE '{{\"subagent\"%'",
            col("name"),
            col("title"),
            col("cwd"),
            col("rollout_path"),
        );
        let mut threads: Vec<CodexThread> = Vec::new();
        if let Ok(mut stmt) = conn.prepare(&format!("{select} AND {updated} >= ?1 ORDER BY 6 DESC")) {
            if let Ok(rows) = stmt.query_map([now_ms - CODEX_RECENT_WINDOW_MS], codex_thread_from_row) {
                threads.extend(rows.flatten());
            }
        }
        let known: HashSet<String> = threads.iter().map(|t| t.id.clone()).collect();
        let older: Vec<&String> = unread_ids.iter().filter(|id| !known.contains(*id)).collect();
        if !older.is_empty() {
            let placeholders = vec!["?"; older.len()].join(",");
            if let Ok(mut stmt) = conn.prepare(&format!("{select} AND id IN ({placeholders})")) {
                if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(older.iter()), codex_thread_from_row) {
                    threads.extend(rows.flatten());
                }
            }
        }
        Some((unread_ids, threads))
    }

    fn read_codex_unread_ids(&mut self, root: &Path, now_ms: i64) -> (Arc<HashSet<String>>, u64) {
        let path = root.join(".codex-global-state.json");
        let Some(stamp) = file_stamp(&path) else {
            if self.codex_unread_cache.take().is_some() {
                self.codex_unread_gen = self.codex_unread_gen.wrapping_add(1).max(1);
            }
            return (Arc::new(HashSet::new()), self.codex_unread_gen);
        };
        let state_unchanged = self
            .codex_unread_cache
            .as_ref()
            .is_some_and(|(cached_path, cached_stamp, _, _, _)| {
                cached_path == &path && cached_stamp == &stamp
            });
        let identity = self.codex_identity(root, now_ms, !state_unchanged);
        if let Some((cached_path, cached_stamp, cached_id, cached_gen, ids)) = &self.codex_unread_cache {
            if cached_path == &path && cached_stamp == &stamp && cached_id == &identity {
                return (Arc::clone(ids), *cached_gen);
            }
        }
        let parsed = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if let Some(json) = &parsed {
            self.codex_activity_ms = codex_activity_times(json);
        }
        let ids = Arc::new(
            parsed
                .map(|json| codex_unread_ids(&json, identity.as_deref()))
                .unwrap_or_default(),
        );
        self.codex_unread_gen = self.codex_unread_gen.wrapping_add(1).max(1);
        let gen = self.codex_unread_gen;
        self.codex_unread_cache = Some((path, stamp, identity, gen, Arc::clone(&ids)));
        (ids, gen)
    }

    fn codex_identity(&mut self, root: &Path, now_ms: i64, force_check: bool) -> Option<String> {
        let path = root.join("auth.json");
        if !force_check {
            if let Some((cached_path, checked_at_ms, _, identity)) = &self.codex_identity_cache {
                if cached_path == &path
                    && now_ms >= *checked_at_ms
                    && now_ms - *checked_at_ms < CODEX_DIR_AND_AUTH_TTL_MS
                {
                    return identity.clone();
                }
            }
        }
        let stamp = file_stamp(&path);
        if let Some((cached_path, checked_at_ms, cached_stamp, identity)) = &mut self.codex_identity_cache {
            if cached_path == &path && *cached_stamp == stamp {
                *checked_at_ms = now_ms;
                return identity.clone();
            }
        }
        let identity = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|json| codex_identity_key(&json));
        self.codex_identity_cache = Some((path, now_ms, stamp, identity.clone()));
        identity
    }

    /// Follows `task_started` / `task_complete` / `turn_aborted` and commentary notes
    /// (port of `CodexTurnStateReader`).
    fn codex_turn_state(&mut self, path: &Path, len: u64) -> &CodexTurnState {
        let needs_reload = match self.codex_turns.get(path) {
            Some(known) if known.offset == len => false,
            _ => true,
        };
        if needs_reload {
            if let Some(known) = self.codex_turns.get(path).filter(|k| k.offset < len).cloned() {
                let next = advance_lines(path, known.offset, len, known, |progress, line| {
                    if let Some(ts) = line_timestamp_ms(line) {
                        progress.state.last_event_ms = Some(ts);
                    }
                    match codex_turn_event(line) {
                        Some(CodexTurnEvent::Started(at)) => {
                            progress.state = CodexTurnState {
                                running: true,
                                started_at_ms: at,
                                activity: None,
                                last_event_ms: progress.state.last_event_ms,
                            };
                        }
                        Some(CodexTurnEvent::Ended) => {
                            progress.state = CodexTurnState {
                                last_event_ms: progress.state.last_event_ms,
                                ..CodexTurnState::default()
                            };
                        }
                        Some(CodexTurnEvent::Note(text)) => progress.state.activity = Some(text),
                        None => {}
                    }
                });
                self.codex_turns.insert(path.to_path_buf(), next);
            } else {
                let mut state = CodexTurnState::default();
                let mut note: Option<String> = None;
                let mut first = true;
                let offset = scan_backward(path, len, |line| {
                    if first {
                        first = false;
                        state.last_event_ms = line_timestamp_ms(line);
                    }
                    match codex_turn_event(line) {
                        Some(CodexTurnEvent::Started(at)) => {
                            state.running = true;
                            state.started_at_ms = at;
                            state.activity = note.take();
                            true
                        }
                        Some(CodexTurnEvent::Ended) => true,
                        Some(CodexTurnEvent::Note(text)) => {
                            note.get_or_insert(text);
                            false
                        }
                        None => false,
                    }
                });
                self.codex_turns
                    .insert(path.to_path_buf(), CodexTurnProgress { offset, state });
            }
        }
        &self.codex_turns.get(path).expect("inserted").state
    }

    fn codex_preview(&mut self, path: &Path, stamp: &FileStamp) -> &CodexPreview {
        let hit = self
            .codex_previews
            .get(path)
            .is_some_and(|(cached, _)| cached == stamp);
        if !hit {
            let mut lines: Vec<String> = Vec::new();
            scan_backward(path, stamp.len, |line| {
                if !line.contains("\"event_msg\"") {
                    return false;
                }
                lines.push(line.to_string());
                line.contains("\"task_started\"")
            });
            let mut preview = CodexPreview::default();
            for line in lines.iter().rev() {
                preview.apply(line);
            }
            self.codex_previews
                .insert(path.to_path_buf(), (stamp.clone(), preview));
        }
        &self.codex_previews.get(path).expect("inserted").1
    }

    // -- Claude Desktop ------------------------------------------------------

    fn claude_support_dirs(&mut self, now_ms: i64) -> Vec<PathBuf> {
        if let Some(override_dirs) = &self.claude_support_dirs_override {
            return override_dirs.clone();
        }
        if let Some((checked_at_ms, dirs)) = &self.claude_support_dirs_cache {
            if now_ms >= *checked_at_ms && now_ms - *checked_at_ms < CLAUDE_SUPPORT_DIRS_TTL_MS {
                return dirs.clone();
            }
        }
        let dirs = crate::claude::claude_desktop_support_roots(None);
        self.claude_support_dirs_cache = Some((now_ms, dirs.clone()));
        dirs
    }

    /// Unread tasks, unarchived session ids, and running/background tasks for Claude Desktop.
    #[allow(clippy::type_complexity)]
    fn collect_claude(
        &mut self,
        claude_root: &Path,
        now_ms: i64,
    ) -> Option<(Vec<DesktopUnreadTask>, Arc<HashSet<String>>, Vec<DesktopRunningTask>)> {
        let support_dirs = self.claude_support_dirs(now_ms);
        if support_dirs.is_empty() {
            return None;
        }
        let sessions = self.read_claude_sessions(&support_dirs)?;
        let active_support = if support_dirs.len() == 1 {
            support_dirs.first().cloned()
        } else if self.claude_support_dirs_override.is_some() {
            crate::claude::pick_active_claude_support_dir(&support_dirs)
                .or_else(|| support_dirs.first().cloned())
        } else {
            crate::claude::pick_active_claude_support_dir(&support_dirs)
        };

        let (store_unread, store_committed_at_ms) = active_support
            .as_deref()
            .map(|dir| self.claude_leveldb_unread(dir))
            .unwrap_or_else(|| (Arc::new(HashSet::new()), i64::MIN));
        let shown_session = active_support
            .as_deref()
            .map(|dir| self.claude_log_state(dir))
            .unwrap_or(ClaudeShownSession::Unknown);

        let app = self.app("claude");
        let mut running = Vec::new();
        let mut foreground_ids = HashSet::new();
        let mut waiting_ids = HashSet::new();
        let mut background_ids = HashSet::new();
        let mut followed_transcripts = HashSet::new();

        for session in sessions.values() {
            if session.archived || !app.running {
                continue;
            }
            let wants_status_check = self.claude_waiting_ids.contains(&session.id)
                || self.claude_background_ids.contains(&session.id)
                || session.starting_since_ms.is_some()
                || now_ms - session.modified_ms < STATUS_CHECK_WINDOW_MS
                || session
                    .last_activity_ms
                    .is_some_and(|at| now_ms - at < STATUS_CHECK_WINDOW_MS);
            if !wants_status_check {
                continue;
            }

            let transcript = self.claude_transcript(claude_root, session, now_ms);
            let stamp = transcript.as_deref().and_then(file_stamp);
            let mut turn_status = ClaudeTurnStatus::Ended;
            let mut activity = ClaudeActivity::default();
            let mut background_task = None;

            if let (Some(path), Some(stamp)) = (transcript.as_deref(), stamp.as_ref()) {
                followed_transcripts.insert(path.to_path_buf());
                turn_status = self.claude_turn_status(path, stamp);
                if turn_status == ClaudeTurnStatus::WaitingForUser {
                    waiting_ids.insert(session.id.clone());
                } else if turn_status == ClaudeTurnStatus::Running {
                    activity = self.claude_activity(path, stamp.len);
                }
                if let Some(launched) = app.launched_at_ms {
                    background_task = self.claude_background(path, stamp.len, launched);
                }
            }

            let title = session_title(session.title.as_deref(), None, "Claude 会话");
            let workspace_label = session
                .workspace_path
                .as_deref()
                .and_then(workspace_basename)
                .map(str::to_string);

            let latest_activity = stamp
                .as_ref()
                .map_or(0, |s| s.modified_ms)
                .max(session.last_activity_ms.unwrap_or(0))
                .max(session.modified_ms);

            if turn_status == ClaudeTurnStatus::Running && now_ms - latest_activity < QUIET_LIMIT_MS {
                foreground_ids.insert(session.id.clone());
                running.push(DesktopRunningTask {
                    id: session.id.clone(),
                    platform: "claude".into(),
                    title: title.clone(),
                    workspace_path: session.workspace_path.clone(),
                    workspace_label: workspace_label.clone(),
                    started_at_ms: activity
                        .started_at_ms
                        .or(session.last_turn_edge_ms)
                        .or(session.last_activity_ms)
                        .unwrap_or(session.modified_ms),
                    current_step: activity.current_step,
                    is_background: false,
                    blocks_completion: true,
                });
            } else if turn_status != ClaudeTurnStatus::WaitingForUser {
                if let Some(starting_at) = session.starting_since_ms {
                    if now_ms - starting_at < QUIET_LIMIT_MS {
                        foreground_ids.insert(session.id.clone());
                        running.push(DesktopRunningTask {
                            id: session.id.clone(),
                            platform: "claude".into(),
                            title: title.clone(),
                            workspace_path: session.workspace_path.clone(),
                            workspace_label: workspace_label.clone(),
                            started_at_ms: starting_at,
                            current_step: Some("Starting".into()),
                            is_background: false,
                            blocks_completion: true,
                        });
                    }
                }
            }

            if let Some((bg_started, bg_activity)) = background_task {
                background_ids.insert(session.id.clone());
                if !foreground_ids.contains(&session.id) {
                    running.push(DesktopRunningTask {
                        id: session.id.clone(),
                        platform: "claude".into(),
                        title,
                        workspace_path: session.workspace_path.clone(),
                        workspace_label,
                        started_at_ms: bg_started,
                        current_step: bg_activity,
                        is_background: true,
                        blocks_completion: true,
                    });
                }
            }
        }

        self.claude_waiting_ids = waiting_ids.clone();
        self.claude_background_ids = background_ids;
        self.claude_activities.retain(|p, _| followed_transcripts.contains(p));
        self.claude_backgrounds.retain(|p, _| followed_transcripts.contains(p));
        self.claude_turns.retain(|p, _| followed_transcripts.contains(p));

        let finished_turns: HashSet<String> = self
            .running_ids
            .get("claude")
            .map(|prev| {
                prev.iter()
                    .filter(|id| {
                        !foreground_ids.contains(*id)
                            && !waiting_ids.contains(*id)
                            && sessions.get(*id).is_some_and(|s| !s.archived)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let active = self.was_active_since("claude", self.previous.generated_at_ms);
        let unread_ids = self.claude.update(
            &store_unread,
            store_committed_at_ms,
            &sessions,
            &finished_turns,
            &waiting_ids,
            active,
            || shown_session.clone(),
            now_ms,
        );

        let mut unread = Vec::new();
        for id in unread_ids {
            let Some(session) = sessions.get(&id) else {
                continue;
            };
            if session.archived {
                continue;
            }
            let transcript = self.claude_transcript(claude_root, session, now_ms);
            let preview = transcript
                .as_deref()
                .and_then(|p| file_stamp(p).map(|stamp| (p, stamp)))
                .map(|(p, stamp)| self.claude_preview(p, &stamp))
                .unwrap_or_default();
            let completed_at_ms = preview
                .replied_ms
                .or(session.last_turn_edge_ms)
                .or(session.last_activity_ms)
                .unwrap_or(session.modified_ms);
            unread.push(DesktopUnreadTask {
                id: session.id.clone(),
                platform: "claude".into(),
                title: session_title(session.title.as_deref(), preview.prompt.as_deref(), "Claude 会话"),
                workspace_path: session.workspace_path.clone(),
                workspace_label: session
                    .workspace_path
                    .as_deref()
                    .and_then(workspace_basename)
                    .map(str::to_string),
                completed_at_ms,
                turn_duration_ms: preview.duration_ms,
                last_user_prompt: preview.prompt,
                last_reply_preview: preview.reply,
                parent_id: None,
            });
        }

        let existing = Arc::new(
            sessions
                .values()
                .filter(|s| !s.archived)
                .map(|s| s.id.clone())
                .collect(),
        );
        Some((unread, existing, running))
    }

    fn read_claude_sessions(&mut self, support_dirs: &[PathBuf]) -> Option<HashMap<String, ClaudeSession>> {
        let mut sessions: HashMap<String, ClaudeSession> = HashMap::new();
        let mut live_paths = HashSet::new();
        let mut found_sessions_dir = false;

        for support_dir in support_dirs {
            let base = support_dir.join("claude-code-sessions");
            if !base.is_dir() {
                continue;
            }
            found_sessions_dir = true;
            let mut pending = vec![base];
            while let Some(dir) = pending.pop() {
                let Ok(entries) = fs::read_dir(dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let Ok(kind) = entry.file_type() else {
                        continue;
                    };
                    let path = entry.path();
                    if kind.is_dir() {
                        pending.push(path);
                        continue;
                    }
                    if !kind.is_file() {
                        continue;
                    }
                    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if !name.starts_with("local_") || !name.ends_with(".json") {
                        continue;
                    }
                    let Some(stamp) = file_stamp(&path) else {
                        continue;
                    };
                    live_paths.insert(path.clone());
                    let session = if let Some((cached_stamp, cached)) = self.claude.session_cache.get(&path) {
                        if cached_stamp == &stamp {
                            Some(cached.clone())
                        } else if let Some(parsed) = parse_claude_session_file(&path, &stamp) {
                            self.claude.session_cache.insert(path, (stamp, parsed.clone()));
                            Some(parsed)
                        } else {
                            None
                        }
                    } else if let Some(parsed) = parse_claude_session_file(&path, &stamp) {
                        self.claude.session_cache.insert(path, (stamp, parsed.clone()));
                        Some(parsed)
                    } else {
                        None
                    };
                    if let Some(session) = session {
                        let replace = sessions
                            .get(&session.id)
                            .is_none_or(|prev| session.modified_ms >= prev.modified_ms);
                        if replace {
                            sessions.insert(session.id.clone(), session);
                        }
                    }
                }
            }
        }

        self.claude.session_cache.retain(|p, _| live_paths.contains(p));
        if !found_sessions_dir && sessions.is_empty() {
            return None;
        }
        Some(sessions)
    }

    fn claude_leveldb_unread(&mut self, support_dir: &Path) -> (Arc<HashSet<String>>, i64) {
        let dir = support_dir.join("Local Storage/leveldb");
        let Ok(entries) = fs::read_dir(&dir) else {
            return (Arc::new(HashSet::new()), i64::MIN);
        };
        let mut files: BTreeMap<PathBuf, FileStamp> = BTreeMap::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if matches!(ext, "ldb" | "sst" | "log") {
                if let Some(stamp) = file_stamp(&path) {
                    files.insert(path, stamp);
                }
            }
        }
        if let Some(cached) = &self.claude_leveldb_cache {
            if cached.dir == dir && cached.stamp == files {
                return (Arc::clone(&cached.unread_ids), cached.committed_at_ms);
            }
        }
        let committed_at_ms = files
            .iter()
            .filter(|(p, _)| p.extension().and_then(|e| e.to_str()) == Some("log"))
            .map(|(_, s)| s.modified_ms)
            .max()
            .unwrap_or(i64::MIN);
        let unread_ids = Arc::new(read_claude_leveldb_unread(&files));
        self.claude_leveldb_cache = Some(ClaudeLevelDbCache {
            dir,
            stamp: files,
            unread_ids: Arc::clone(&unread_ids),
            committed_at_ms,
        });
        (unread_ids, committed_at_ms)
    }

    fn claude_log_state(&mut self, support_dir: &Path) -> ClaudeShownSession {
        let log_path = support_dir.join("logs/main.log");
        let Some(stamp) = file_stamp(&log_path) else {
            return ClaudeShownSession::Unknown;
        };
        if let Some((cached_path, cached_stamp, shown, _)) = &self.claude_log_cache {
            if cached_path == &log_path && cached_stamp == &stamp {
                return shown.clone();
            }
        }
        let (shown, changes) = read_claude_main_log(&log_path, stamp.len);
        self.claude_log_cache = Some((log_path, stamp, shown.clone(), changes));
        shown
    }

    fn claude_transcript(&mut self, claude_root: &Path, session: &ClaudeSession, now_ms: i64) -> Option<PathBuf> {
        let cli_id = session.cli_session_id.as_deref()?;
        let active_at_ms = session.last_activity_ms.unwrap_or(session.modified_ms);
        if let Some((cached_cli, cached_path, found_at_ms)) = self.claude_transcripts.get(&session.id) {
            if cached_cli == cli_id {
                let stale = file_stamp(cached_path)
                    .is_none_or(|s| active_at_ms > s.modified_ms && active_at_ms > *found_at_ms);
                if !stale {
                    return Some(cached_path.clone());
                }
            }
        }

        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(workspace) = session.workspace_path.as_deref() {
            let encoded = encode_claude_project_dir(workspace);
            let direct = claude_root
                .join("projects")
                .join(encoded)
                .join(format!("{cli_id}.jsonl"));
            if direct.is_file() {
                candidates.push(direct);
            }
        }
        if candidates.is_empty() {
            let projects_dir = claude_root.join("projects");
            if let Ok(entries) = fs::read_dir(&projects_dir) {
                for entry in entries.flatten() {
                    let p = entry.path().join(format!("{cli_id}.jsonl"));
                    if p.is_file() {
                        candidates.push(p);
                    }
                }
            }
        }
        let chosen = candidates
            .into_iter()
            .filter_map(|p| file_stamp(&p).map(|s| (s.modified_ms, p)))
            .max_by_key(|(m, _)| *m)
            .map(|(_, p)| p);
        if let Some(path) = &chosen {
            self.claude_transcripts
                .insert(session.id.clone(), (cli_id.to_string(), path.clone(), now_ms));
        }
        chosen
    }

    fn claude_turn_status(&mut self, path: &Path, stamp: &FileStamp) -> ClaudeTurnStatus {
        if let Some((cached, status)) = self.claude_turns.get(path) {
            if cached == stamp {
                return *status;
            }
        }
        let mut status = ClaudeTurnStatus::Ended;
        scan_backward(path, stamp.len, |line| {
            if let Some(next) = classify_claude_turn_line(line) {
                status = next;
                true
            } else {
                false
            }
        });
        self.claude_turns.insert(path.to_path_buf(), (stamp.clone(), status));
        status
    }

    fn claude_activity(&mut self, path: &Path, len: u64) -> ClaudeActivity {
        if let Some(known) = self.claude_activities.get(path) {
            if known.offset == len {
                return known.state.clone();
            }
            if known.offset < len {
                let next = advance_lines(path, known.offset, len, known.clone(), |progress, line| {
                    progress.apply(line);
                });
                self.claude_activities.insert(path.to_path_buf(), next.clone());
                return next.state;
            }
        }
        let mut collected: Vec<String> = Vec::new();
        let offset = scan_backward(path, len, |line| {
            collected.push(line.to_string());
            claude_is_turn_opener(line)
        });
        let mut progress = ClaudeActivityProgress {
            offset,
            ..ClaudeActivityProgress::default()
        };
        for line in collected.iter().rev() {
            progress.apply(line);
        }
        self.claude_activities.insert(path.to_path_buf(), progress.clone());
        progress.state
    }

    fn claude_background(&mut self, path: &Path, len: u64, cutoff_ms: i64) -> Option<(i64, Option<String>)> {
        let known = self
            .claude_backgrounds
            .get(path)
            .filter(|k| k.offset <= len)
            .cloned()
            .unwrap_or_else(|| ClaudeBackgroundProgress {
                offset: len.saturating_sub(MAX_SCAN_BYTES),
                ..ClaudeBackgroundProgress::default()
            });
        let known = if known.offset < len {
            advance_lines(path, known.offset, len, known, |progress, line| progress.apply(line))
        } else {
            known
        };
        self.claude_backgrounds.insert(path.to_path_buf(), known.clone());
        let mut running: Vec<&ClaudeBackgroundTask> = known
            .pending
            .values()
            .filter(|t| t.started_ms > cutoff_ms)
            .collect();
        running.sort_by_key(|t| t.started_ms);
        let first = running.first()?;
        let activities: Vec<String> = running.iter().filter_map(|t| t.activity.clone()).collect();
        Some((first.started_ms, (!activities.is_empty()).then(|| activities.join(" · "))))
    }

    fn claude_preview(&mut self, path: &Path, stamp: &FileStamp) -> ClaudePreview {
        if let Some((cached, preview)) = self.claude_previews.get(path) {
            if cached == stamp {
                return preview.clone();
            }
        }
        let mut preview = ClaudePreview::default();
        scan_backward(path, stamp.len, |line| preview.apply_backward(line));
        self.claude_previews.insert(path.to_path_buf(), (stamp.clone(), preview.clone()));
        preview
    }

    // -- caches --------------------------------------------------------------

    fn read_pbtxt_cached(&mut self, path: &Path) -> (Option<Arc<PbtxtAnnotation>>, Option<FileStamp>) {
        let Some(stamp) = file_stamp(path) else {
            self.pbtxt_cache.remove(path);
            return (None, None);
        };
        if let Some((cached_stamp, cached)) = self.pbtxt_cache.get(path) {
            if cached_stamp == &stamp {
                return (Some(Arc::clone(cached)), Some(stamp));
            }
        }
        if stamp.len > 256 * 1024 {
            return (None, None);
        }
        let Ok(text) = fs::read_to_string(path) else {
            return (None, None);
        };
        let parsed = Arc::new(parse_pbtxt_annotation(&text));
        self.pbtxt_cache
            .insert(path.to_path_buf(), (stamp.clone(), Arc::clone(&parsed)));
        (Some(parsed), Some(stamp))
    }
}

struct ActiveChild {
    id: String,
    ancestors: Vec<String>,
    agent_name: Option<String>,
    title: Option<String>,
    meta: AgySubagentMeta,
    activity: Option<String>,
}

fn format_agy_subagent(child: &ActiveChild) -> String {
    let is_browser = child
        .meta
        .type_name
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("browser"))
        || child
            .agent_name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case("browser"));
    if is_browser {
        let detail = child
            .activity
            .clone()
            .or_else(|| {
                child
                    .meta
                    .role
                    .clone()
                    .filter(|r| !r.eq_ignore_ascii_case("browser"))
            })
            .or_else(|| {
                child
                    .title
                    .clone()
                    .filter(|t| !t.eq_ignore_ascii_case("browser"))
            });
        match detail {
            Some(detail) => format!("Browser · {detail}"),
            None => "Browser".to_string(),
        }
    } else {
        let role = child
            .meta
            .role
            .clone()
            .or_else(|| child.agent_name.clone())
            .or_else(|| child.title.clone())
            .unwrap_or_else(|| "subagent".to_string());
        match child.activity.as_deref().filter(|a| *a != role) {
            Some(act) => format!("Subagent · {role} · {act}"),
            None => format!("Subagent · {role}"),
        }
    }
}

fn compute_agy_delegation(
    row_last_modified_ms: Option<i64>,
    children: &[ActiveChild],
    desc_ids: &HashSet<String>,
    swarm: Option<&(FileStamp, Arc<AgySwarmManifest>)>,
    raws: &BTreeMap<String, AgyDbRow>,
    now_ms: i64,
    next_quiet_expiry: &mut Option<i64>,
) -> (bool, Option<String>) {
    let mut delegation_parts: Vec<String> = Vec::new();
    let has_active_delegation = if let Some((swarm_stamp, swarm)) = swarm {
        let eligible: Vec<(&String, &AgySwarmMember)> = swarm
            .members
            .iter()
            .filter(|(name, m)| {
                !m.killed
                    && m.role != "coordinator"
                    && !is_auxiliary_agy_agent(name)
                    && !raws.get(&m.conversation_id).is_some_and(|r| r.killed)
            })
            .collect();
        let swarm_latest_ms = swarm_stamp
            .modified_ms
            .max(row_last_modified_ms.unwrap_or(0));
        let swarm_recent = swarm_latest_ms == 0 || now_ms - swarm_latest_ms < QUIET_LIMIT_MS;
        let has_nudged = eligible.iter().any(|(_, m)| m.last_nudged_seq > m.last_read_seq);
        if swarm_recent && swarm_latest_ms > 0 && has_nudged {
            let exp = swarm_latest_ms.saturating_add(QUIET_LIMIT_MS);
            *next_quiet_expiry = Some(next_quiet_expiry.map_or(exp, |cur| cur.min(exp)));
        }
        let active_names: Vec<&str> = eligible
            .iter()
            .filter(|(_, m)| {
                desc_ids.contains(&m.conversation_id)
                    || (swarm_recent && m.last_nudged_seq > m.last_read_seq)
            })
            .map(|(name, _)| name.as_str())
            .collect();
        if !active_names.is_empty() {
            let total = eligible.len().max(active_names.len());
            delegation_parts.push(format!(
                "Swarm ({}/{}) · {}",
                active_names.len(),
                total,
                active_names.join(", ")
            ));
        }
        let swarm_conv_ids: HashSet<&str> = swarm
            .members
            .values()
            .map(|m| m.conversation_id.as_str())
            .collect();
        let mut has_extra = false;
        for child in children {
            let in_swarm = swarm_conv_ids.contains(child.id.as_str())
                || child
                    .ancestors
                    .iter()
                    .take(child.ancestors.len().saturating_sub(1))
                    .any(|anc| swarm_conv_ids.contains(anc.as_str()));
            if !in_swarm {
                has_extra = true;
                let label = format_agy_subagent(child);
                if !delegation_parts.contains(&label) {
                    delegation_parts.push(label);
                }
            }
        }
        !active_names.is_empty() || has_extra
    } else {
        for child in children {
            let label = format_agy_subagent(child);
            if !delegation_parts.contains(&label) {
                delegation_parts.push(label);
            }
        }
        !children.is_empty()
    };
    (
        has_active_delegation,
        (!delegation_parts.is_empty()).then(|| delegation_parts.join(" · ")),
    )
}

fn parse_external_bg_task_file(path: &Path) -> Option<ExternalBgTaskRecord> {
    let bytes = fs::read(path).ok()?;
    let record = serde_json::from_slice::<Value>(&bytes).ok()?;
    if record.get("schema_version").and_then(Value::as_i64) != Some(1) {
        return None;
    }
    let platform = record.get("platform").and_then(Value::as_str)?.to_string();
    let thread_id = record
        .get("thread_id")
        .and_then(Value::as_str)
        .filter(|id| is_safe_agy_id(id))?
        .to_string();
    let task_id = record
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?
        .to_string();
    let name = record
        .get("name")
        .and_then(Value::as_str)
        .and_then(flattened)?;
    let status = record.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "starting" | "running") {
        return None;
    }
    let created_ms = record
        .get("created_at")
        .and_then(Value::as_str)
        .and_then(parse_timestamp_ms)?;
    let started_ms = record
        .get("started_at")
        .and_then(Value::as_str)
        .and_then(parse_timestamp_ms)
        .unwrap_or(created_ms);
    let activity = record
        .get("activity")
        .and_then(Value::as_str)
        .and_then(flattened)
        .unwrap_or(name);
    Some(ExternalBgTaskRecord {
        platform,
        thread_id,
        task_id,
        created_ms,
        started_ms,
        activity,
    })
}

fn agy_transcript(brain: &Path, id: &str) -> PathBuf {
    brain.join(id).join(".system_generated/logs/transcript.jsonl")
}

// ---------------------------------------------------------------------------
// Antigravity transcript readers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct AgyStep {
    title: String,
    status: String,
}

/// The latest turn of an Antigravity conversation, built from its transcript.
#[derive(Debug, Clone, Default)]
struct AgyTurn {
    prompt: Option<String>,
    prompt_ms: Option<i64>,
    prompt_step_index: Option<i64>,
    reply: Option<String>,
    user_input: Option<String>,
    steps: Vec<AgyStep>,
    note: Option<String>,
    described: Option<String>,
    last_ms: Option<i64>,
    waiting: bool,
    pending_pause_steps: Vec<i64>,
    remaining_calls: usize,
    has_pending_model_turn: bool,
}

impl AgyTurn {
    fn activity(&self) -> Option<String> {
        if let Some(index) = self.steps.iter().position(|s| s.status == "in_progress") {
            return Some(format!("{}/{} {}", index + 1, self.steps.len(), self.steps[index].title));
        }
        self.note.clone().or_else(|| self.described.clone())
    }

    fn duration_ms(&self) -> Option<i64> {
        match (self.prompt_ms, self.last_ms) {
            (Some(start), Some(end)) if end >= start => Some(end - start),
            _ => None,
        }
    }

    fn apply(&mut self, line: &str) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let source = entry.get("source").and_then(Value::as_str).unwrap_or("");
        let ts = entry.get("created_at").and_then(Value::as_str).and_then(parse_timestamp_ms);
        match (kind, source) {
            ("USER_INPUT", "USER_EXPLICIT") => {
                self.waiting = false;
                self.pending_pause_steps.clear();
                self.remaining_calls = 0;
                if let Some(prompt) = antigravity_human_text(entry.get("content").and_then(Value::as_str)) {
                    *self = AgyTurn {
                        prompt: Some(prompt),
                        prompt_ms: ts,
                        prompt_step_index: entry
                            .get("step_index")
                            .and_then(Value::as_i64)
                            .filter(|&s| s > 0),
                        last_ms: ts,
                        has_pending_model_turn: true,
                        ..AgyTurn::default()
                    };
                }
            }
            ("GENERIC", "MODEL") => {
                if ts.is_some() {
                    self.last_ms = ts;
                }
                self.has_pending_model_turn = true;
                if !self.waiting || entry.get("status").and_then(Value::as_str) == Some("RUNNING") {
                    return;
                }
                if let Some(step) = entry.get("step_index").and_then(Value::as_i64) {
                    if !self.pending_pause_steps.is_empty() {
                        self.pending_pause_steps.retain(|&idx| idx != step);
                        self.waiting = !self.pending_pause_steps.is_empty();
                        return;
                    }
                }
                self.remaining_calls = self.remaining_calls.saturating_sub(1);
                if self.remaining_calls == 0 {
                    self.waiting = false;
                }
            }
            ("PLANNER_RESPONSE", "MODEL") => {
                if ts.is_some() {
                    self.last_ms = ts;
                }
                let content = entry.get("content").and_then(Value::as_str);
                let summary = reply_summary_opt(content);
                if summary.is_some() {
                    self.reply = summary.clone();
                }
                let calls = entry.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default();
                let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
                self.has_pending_model_turn = status.eq_ignore_ascii_case("RUNNING")
                    || status.eq_ignore_ascii_case("PENDING")
                    || !calls.is_empty();
                let pause_offsets: Vec<usize> = calls
                    .iter()
                    .enumerate()
                    .filter_map(|(i, call)| antigravity_call_pauses_for_user(call).then_some(i))
                    .collect();
                self.waiting = !pause_offsets.is_empty();
                self.pending_pause_steps = match entry.get("step_index").and_then(Value::as_i64) {
                    Some(step) => pause_offsets.iter().map(|i| step + (*i as i64) + 1).collect(),
                    None => Vec::new(),
                };
                self.remaining_calls = if self.waiting { calls.len() } else { 0 };
                if let Some(input) = antigravity_user_input(&calls) {
                    self.user_input = Some(input);
                }
                let mut focus = None;
                for call in &calls {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = call_args(call);
                    match name {
                        "update_steps" => {
                            let items = args
                                .and_then(|a| a.get("steps"))
                                .map(arg_value)
                                .and_then(|v| v.as_array().cloned())
                                .unwrap_or_default();
                            self.steps = items
                                .into_iter()
                                .filter_map(|item| {
                                    let title = item.get("title").and_then(Value::as_str).and_then(flattened)?;
                                    let status = item
                                        .get("status")
                                        .and_then(Value::as_str)
                                        .unwrap_or("pending")
                                        .to_string();
                                    Some(AgyStep { title, status })
                                })
                                .collect();
                        }
                        "update_focus" => {
                            if let Some(text) = arg_string(args, "focus").as_deref().and_then(flattened) {
                                focus = Some(text);
                            }
                        }
                        _ => {
                            if let Some(tool) = antigravity_tool_activity(call) {
                                self.described = Some(tool);
                            }
                        }
                    }
                }
                if self.waiting {
                    self.note = None;
                    self.described = None;
                } else if let Some(focus) = focus {
                    self.note = Some(focus);
                } else if let Some(summary) = summary {
                    self.note = Some(summary);
                }
            }
            _ => {}
        }
    }
}

fn agy_is_prompt(line: &str) -> bool {
    let Ok(entry) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    entry.get("type").and_then(Value::as_str) == Some("USER_INPUT")
        && entry.get("source").and_then(Value::as_str) == Some("USER_EXPLICIT")
        && antigravity_human_text(entry.get("content").and_then(Value::as_str)).is_some()
}

#[derive(Debug, Clone, Default)]
struct AgyTurnProgress {
    offset: u64,
    turn: AgyTurn,
}

impl HasOffset for AgyTurnProgress {
    fn set_offset(&mut self, offset: u64) {
        self.offset = offset;
    }
}

#[derive(Debug, Clone, Default)]
struct AgyBackgroundStep {
    started_ms: Option<i64>,
    call_activity: Option<String>,
    fallback_activity: Option<String>,
    is_daemon: bool,
}

impl AgyBackgroundStep {
    fn activity(&self) -> Option<String> {
        self.call_activity
            .clone()
            .or_else(|| self.fallback_activity.clone())
    }
}

/// Maps Antigravity background step indices (`steps.status == 2` in
/// `conversations/<id>.db`) to their tool call and `GENERIC` descriptors.
#[derive(Debug, Clone, Default)]
struct AgyBackgroundProgress {
    offset: u64,
    steps: HashMap<i64, AgyBackgroundStep>,
    latest_user_step_index: Option<i64>,
}

impl HasOffset for AgyBackgroundProgress {
    fn set_offset(&mut self, offset: u64) {
        self.offset = offset;
    }
}

impl AgyBackgroundProgress {
    fn apply(&mut self, line: &str) {
        let is_user_input = line.contains("\"USER_INPUT\"") && line.contains("\"USER_EXPLICIT\"");
        let is_bg_generic = line.contains("Tool is running as a background task");
        let is_bg_call = line.contains("\"PLANNER_RESPONSE\"")
            && (line.contains("\"run_command\"")
                || line.contains("\"schedule\"")
                || line.contains("\"run_workflow\""));
        if !(is_user_input || is_bg_generic || is_bg_call) {
            return;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let ts = entry
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_timestamp_ms);
        match entry.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") if entry.get("source").and_then(Value::as_str) == Some("USER_EXPLICIT") => {
                if antigravity_human_text(entry.get("content").and_then(Value::as_str)).is_some() {
                    if let Some(step_idx) = entry.get("step_index").and_then(Value::as_i64) {
                        self.latest_user_step_index =
                            Some(self.latest_user_step_index.map_or(step_idx, |cur| cur.max(step_idx)));
                    }
                }
            }
            Some("PLANNER_RESPONSE") if entry.get("source").and_then(Value::as_str) == Some("MODEL") => {
                let Some(resp_idx) = entry.get("step_index").and_then(Value::as_i64) else {
                    return;
                };
                for (offset, call) in entry
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    if let Some((activity, is_daemon)) = agy_background_call_info(call) {
                        let step_idx = resp_idx + (offset as i64) + 1;
                        let slot = self.steps.entry(step_idx).or_default();
                        slot.call_activity = Some(activity);
                        slot.is_daemon = is_daemon;
                        if slot.started_ms.is_none() {
                            slot.started_ms = ts;
                        }
                    }
                }
            }
            Some("GENERIC") => {
                let Some(content) = entry.get("content").and_then(Value::as_str) else {
                    return;
                };
                const MARKER: &str = "Tool is running as a background task with task id:";
                let Some(at) = content.find(MARKER) else {
                    return;
                };
                let task_id = content[at + MARKER.len()..]
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                let step_idx = entry
                    .get("step_index")
                    .and_then(Value::as_i64)
                    .or_else(|| {
                        task_id
                            .rsplit_once("/task-")
                            .and_then(|(_, idx)| idx.parse::<i64>().ok())
                    });
                let Some(step_idx) = step_idx else {
                    return;
                };
                let slot = self.steps.entry(step_idx).or_default();
                if ts.is_some() {
                    slot.started_ms = ts;
                }
                if let Some(fallback) = agy_generic_background_fallback(content) {
                    slot.fallback_activity = Some(fallback);
                }
            }
            _ => {}
        }
    }
}

fn agy_background_call_info(call: &Value) -> Option<(String, bool)> {
    let name = call.get("name").and_then(Value::as_str)?;
    let args = call_args(call);
    match name {
        "run_command" => {
            let is_daemon = arg_bool(args.and_then(|a| a.get("IsDaemon")));
            let summary = ["toolSummary", "toolAction", "Description"]
                .into_iter()
                .find_map(|key| arg_string(args, key).as_deref().and_then(flattened));
            let command = || {
                arg_string(args, "CommandLine")
                    .and_then(|v| v.lines().next().and_then(flattened))
            };
            if is_daemon {
                let label = match summary.or_else(command) {
                    Some(label) => format!("Daemon · {label}"),
                    None => "Daemon".to_string(),
                };
                Some((label, true))
            } else {
                summary
                    .or_else(|| command().map(|cmd| format!("Run {cmd}")))
                    .map(|act| (act, false))
            }
        }
        "schedule" => {
            let is_daemon = arg_bool(args.and_then(|a| a.get("IsDaemon")));
            let cron = arg_string(args, "CronExpression")
                .as_deref()
                .and_then(flattened);
            let prompt = arg_string(args, "Prompt").as_deref().and_then(flattened);
            let label = if cron.is_some() {
                match prompt.or(cron) {
                    Some(detail) => format!("Cron · {detail}"),
                    None => "Cron".to_string(),
                }
            } else {
                match prompt {
                    Some(detail) => format!("Timer · {detail}"),
                    None => "Timer".to_string(),
                }
            };
            Some((label, is_daemon))
        }
        "run_workflow" => antigravity_tool_activity(call).map(|act| (act, false)),
        _ => None,
    }
}

fn agy_generic_background_fallback(content: &str) -> Option<String> {
    let at = content.find("Task Description:")?;
    let after = &content[at + "Task Description:".len()..];
    let first_line = after.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        return None;
    }
    let extract_prompt = || -> Option<String> {
        first_line
            .split_once(", Prompt:")
            .map(|(_, p)| p)
            .or_else(|| {
                after
                    .lines()
                    .skip(1)
                    .find_map(|l| l.trim_start().strip_prefix("Prompt:"))
            })
            .and_then(flattened)
    };
    if let Some(rest) = first_line.strip_prefix("Timer:") {
        Some(match extract_prompt().or_else(|| flattened(rest)) {
            Some(detail) => format!("Timer · {detail}"),
            None => "Timer".to_string(),
        })
    } else if let Some(rest) = first_line.strip_prefix("Cron:") {
        Some(match extract_prompt().or_else(|| flattened(rest)) {
            Some(detail) => format!("Cron · {detail}"),
            None => "Cron".to_string(),
        })
    } else {
        flattened(first_line).map(|desc| format!("Run {desc}"))
    }
}

fn is_safe_agy_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('/') && !id.contains('\\') && !id.contains("..")
}

#[derive(Debug, Clone, Default)]
struct AgyAssistantRawTask {
    id: String,
    platform: String,
    origin_session_id: Option<String>,
    name: String,
    activity: Option<String>,
    cwd: Option<String>,
    log_path: Option<String>,
    status: String,
    started_at_ms: Option<i64>,
    worker_pid: Option<i64>,
    pid: Option<i64>,
}

#[derive(Debug, Clone, Default)]
struct AgyAssistantParsedState {
    assistant: Option<(String, Option<String>)>,
    background_tasks: Vec<AgyAssistantRawTask>,
    session_hints: HashMap<String, String>,
    watched_or_queued_ids: HashSet<String>,
    archive_on_stop_ids: HashSet<String>,
    legacy_cache_notified: HashMap<String, i64>,
}

fn parse_agy_assistant_state(json: &Value) -> AgyAssistantParsedState {
    let mut assistant_entry = None;
    if let Some(assistant) = json.get("assistant").and_then(Value::as_object) {
        if assistant.get("enabled").and_then(Value::as_bool) == Some(true) {
            let provider = assistant
                .get("provider")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase());
            if matches!(provider.as_deref(), None | Some("") | Some("antigravity")) {
                if let Some(session_id) = assistant
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| is_safe_agy_id(id))
                {
                    let title = assistant
                        .get("title")
                        .and_then(Value::as_str)
                        .and_then(flattened);
                    assistant_entry = Some((session_id.to_string(), title));
                }
            }
        }
    }

    let mut session_hints = HashMap::new();
    let mut watched_or_queued_ids = HashSet::new();
    let mut archive_on_stop_ids = HashSet::new();
    if let Some(sessions) = json.get("sessions").and_then(Value::as_object) {
        for (key, value) in sessions {
            let Some(record) = value.as_object() else {
                continue;
            };
            let hint = record
                .get("goal")
                .and_then(Value::as_str)
                .and_then(reply_summary)
                .or_else(|| {
                    record
                        .get("projectName")
                        .and_then(Value::as_str)
                        .and_then(flattened)
                })
                .or_else(|| {
                    record
                        .get("title")
                        .and_then(Value::as_str)
                        .and_then(flattened)
                });
            if let Some(hint) = hint {
                session_hints.insert(key.clone(), hint);
            }
            let provider = record
                .get("provider")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "antigravity".into());
            let sid = record
                .get("sessionId")
                .and_then(Value::as_str)
                .or_else(|| key.strip_prefix("antigravity/"))
                .map(str::trim)
                .filter(|id| is_safe_agy_id(id));
            if provider == "antigravity" {
                if let Some(sid) = sid {
                    if record.get("archiveOnStop").and_then(Value::as_bool) == Some(true) {
                        archive_on_stop_ids.insert(sid.to_string());
                    }
                    let has_queued = record
                        .get("queuedDispatches")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| !arr.is_empty());
                    if record.get("watched").and_then(Value::as_bool) == Some(true) || has_queued {
                        watched_or_queued_ids.insert(sid.to_string());
                    }
                }
            }
        }
    }

    let mut legacy_cache_notified = HashMap::new();
    if let Some(notified) = json
        .get("cacheWatch")
        .and_then(|c| c.get("notified"))
        .and_then(Value::as_object)
    {
        for (sid, val) in notified {
            if is_safe_agy_id(sid) {
                if let Some(ms) = val.as_i64().filter(|&n| n > 0) {
                    legacy_cache_notified.insert(sid.clone(), ms);
                }
            }
        }
    }

    let mut background_tasks = Vec::new();
    if assistant_entry.is_some() {
        if let Some(tasks) = json.get("backgroundTasks").and_then(Value::as_object) {
            for (fallback_id, value) in tasks {
                let Some(item) = value.as_object() else {
                    continue;
                };
                let status = item
                    .get("status")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                if !matches!(status.as_str(), "starting" | "running") {
                    continue;
                }
                let task_id = item
                    .get("taskId")
                    .and_then(Value::as_str)
                    .unwrap_or(fallback_id.as_str())
                    .trim();
                if task_id.is_empty() {
                    continue;
                }
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .and_then(flattened)
                    .unwrap_or_else(|| "后台长任务".into());
                let provider = item
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "antigravity".into());
                let origin_session_id = item
                    .get("originSessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| is_safe_agy_id(id))
                    .map(str::to_string);
                let activity = item
                    .get("activity")
                    .and_then(Value::as_str)
                    .and_then(flattened);
                let cwd = item
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let log_path = item
                    .get("logPath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let started_at_ms = item
                    .get("startedAt")
                    .and_then(Value::as_str)
                    .and_then(parse_timestamp_ms);
                let worker_pid = item.get("workerPid").and_then(Value::as_i64);
                let pid = item.get("pid").and_then(Value::as_i64);
                background_tasks.push(AgyAssistantRawTask {
                    id: task_id.to_string(),
                    platform: provider,
                    origin_session_id,
                    name,
                    activity,
                    cwd,
                    log_path,
                    status,
                    started_at_ms,
                    worker_pid,
                    pid,
                });
            }
        }
    }

    AgyAssistantParsedState {
        assistant: assistant_entry,
        background_tasks,
        session_hints,
        watched_or_queued_ids,
        archive_on_stop_ids,
        legacy_cache_notified,
    }
}

#[derive(Debug, Clone, Default)]
struct AgyCacheSignals {
    last_turn_ms: Option<i64>,
    last_prompt_tokens: i64,
    human_turn_count: usize,
    last_human_input: Option<String>,
    waiting_question: bool,
    edited_since_commit: bool,
    last_turn_ran_git_push: bool,
    touched_files: Vec<PathBuf>,
}

const AGY_CACHE_MIN_TOKENS: i64 = 100_000;
const AGY_CACHE_MIN_IDLE_MIN: i64 = 45;
const AGY_CACHE_MAX_IDLE_MIN: i64 = 58;
const AGY_CACHE_SCAN_THROTTLE_MS: i64 = 55_000;
const AGY_CACHE_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const AGY_CACHE_TAIL_BYTES: u64 = 512 * 1_024;

fn is_agy_cache_reminder_window_hm(hour: u32, minute: u32) -> bool {
    let total = hour * 60 + minute;
    (9 * 60 + 30..22 * 60 + 30).contains(&total)
}

fn is_agy_cache_reminder_window_ms(now_ms: i64) -> bool {
    Local
        .timestamp_millis_opt(now_ms)
        .single()
        .is_some_and(|dt| is_agy_cache_reminder_window_hm(dt.hour(), dt.minute()))
}

fn is_synthetic_assistant_input(text: &str) -> bool {
    text.contains("<agy-assistant-guidance")
        || text.contains("<agy-assistant-event")
        || text.contains("<agy-assistant-model-sync")
        || text.contains("<agy-assistant-bg-callback")
        || text.contains("<agy-assistant-scheduled-report")
        || text.contains("<agent-adapter-system-message")
}

fn clean_agy_cache_user_text(raw: &str) -> Option<String> {
    if let Some(start) = raw.find("<USER_REQUEST>") {
        let after = &raw[start + "<USER_REQUEST>".len()..];
        let body = after.find("</USER_REQUEST>").map_or(after, |end| &after[..end]);
        return flattened(body.trim());
    }
    if let Some(start) = raw.find("<agent-adapter-cross-session-message") {
        let after = &raw[start..];
        if let Some(gt) = after.find('>') {
            let content = &after[gt + 1..];
            let body = content
                .find("</agent-adapter-cross-session-message>")
                .map_or(content, |end| &content[..end]);
            return flattened(body.trim());
        }
    }
    antigravity_human_text(Some(raw))
}

fn normalize_compare_path(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        PathBuf::from(resolved.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

fn is_subpath_normalized(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

fn cmd_has_git_subcommand(cmd: &str, subcmd: &str) -> bool {
    for segment in cmd.split(['\n', ';', '&', '|']) {
        let words: Vec<&str> = segment.split_whitespace().collect();
        let Some(git_idx) = words
            .iter()
            .position(|w| *w == "git" || w.ends_with("/git") || w.ends_with("\\git.exe"))
        else {
            continue;
        };
        if words[git_idx + 1..].contains(&subcmd) {
            return true;
        }
    }
    false
}

fn unquote_json_arg(val: Option<&Value>) -> Option<String> {
    let raw = val?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
        if let Ok(decoded) = serde_json::from_str::<String>(raw) {
            let trimmed = decoded.trim().to_string();
            return (!trimmed.is_empty()).then_some(trimmed);
        }
    }
    Some(raw.to_string())
}

fn parse_agy_cache_signals(path: &Path, len: u64, brain_root: &Path) -> Option<AgyCacheSignals> {
    let mut file = File::open(path).ok()?;
    let offset = len.saturating_sub(AGY_CACHE_TAIL_BYTES);
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).ok()?;
    }
    let mut buf = Vec::with_capacity((len - offset) as usize);
    file.read_to_end(&mut buf).ok()?;
    if buf.is_empty() {
        return None;
    }
    let slice = if offset > 0 {
        match buf.iter().position(|&b| b == b'\n') {
            Some(nl) => &buf[nl + 1..],
            None => &buf[..],
        }
    } else {
        &buf[..]
    };
    let text = String::from_utf8_lossy(slice);
    let norm_brain = normalize_compare_path(brain_root);
    let mut out = AgyCacheSignals::default();
    let mut touched = HashSet::new();

    for line in text.lines() {
        if !line.contains("USER_INPUT") && !line.contains("PLANNER_RESPONSE") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match row.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") => {
                out.waiting_question = false;
                let content = row.get("content").and_then(Value::as_str).unwrap_or("");
                if is_synthetic_assistant_input(content) {
                    continue;
                }
                out.last_turn_ran_git_push = false;
                if let Some(cleaned) = clean_agy_cache_user_text(content) {
                    out.human_turn_count += 1;
                    out.last_human_input = Some(cleaned);
                }
            }
            Some("PLANNER_RESPONSE") => {
                out.waiting_question = false;
                if let Some(ts) = row
                    .get("timestamp")
                    .or_else(|| row.get("created_at"))
                    .and_then(Value::as_str)
                    .and_then(parse_timestamp_ms)
                {
                    out.last_turn_ms = Some(ts);
                }
                let prompt_tokens = row.get("input_tokens").and_then(Value::as_i64).unwrap_or(0)
                    + row.get("cache_read_tokens").and_then(Value::as_i64).unwrap_or(0)
                    + row
                        .get("cache_creation_tokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                if prompt_tokens > 0 {
                    out.last_prompt_tokens = prompt_tokens;
                }
                if let Some(calls) = row.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        apply_agy_cache_tool_call(call, &norm_brain, &mut out, &mut touched);
                    }
                }
            }
            _ => {}
        }
    }
    out.touched_files = touched.into_iter().collect();
    Some(out)
}

fn apply_agy_cache_tool_call(
    call: &Value,
    norm_brain: &Path,
    out: &mut AgyCacheSignals,
    touched: &mut HashSet<PathBuf>,
) {
    let name = call.get("name").and_then(Value::as_str).unwrap_or("");
    if name == "ask_question" {
        out.waiting_question = true;
        return;
    }
    let parsed_args = call
        .get("args")
        .filter(|v| v.is_object())
        .cloned()
        .or_else(|| {
            call.get("argumentsJson")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
        });
    let Some(args) = parsed_args else {
        return;
    };
    if matches!(name, "edit_file" | "write_file" | "multi_edit") {
        if name == "write_file" {
            let req_fb = args
                .get("ArtifactMetadata")
                .is_some_and(|m| {
                    m.get("RequestFeedback").and_then(Value::as_bool) == Some(true)
                        || m.as_str().is_some_and(|s| s.contains("RequestFeedback"))
                });
            if req_fb {
                out.waiting_question = true;
            }
        }
        let raw_path = unquote_json_arg(args.get("Path"))
            .or_else(|| unquote_json_arg(args.get("TargetFile")));
        if let Some(raw_path) = raw_path {
            let norm = normalize_compare_path(Path::new(&raw_path));
            if !is_subpath_normalized(&norm, norm_brain) {
                touched.insert(norm);
                out.edited_since_commit = true;
            }
        }
        return;
    }
    if name == "run_command" {
        if let Some(cmd) = unquote_json_arg(args.get("CommandLine")) {
            if cmd_has_git_subcommand(&cmd, "commit") {
                out.edited_since_commit = false;
            }
            if cmd_has_git_subcommand(&cmd, "push") {
                out.last_turn_ran_git_push = true;
            }
        }
    }
}

fn run_git_capture(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out = cmd.output().ok()?;
    out.status.success().then_some(out.stdout)
}

fn parse_porcelain_zero_paths(stdout: &[u8], repo_root: &Path) -> HashSet<PathBuf> {
    let mut dirty = HashSet::new();
    let mut skip_rename_src = false;
    for entry in stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        if skip_rename_src {
            skip_rename_src = false;
            continue;
        }
        if entry.len() <= 3 {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        let rel = String::from_utf8_lossy(&entry[3..]);
        dirty.insert(normalize_compare_path(&repo_root.join(rel.as_ref())));
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            skip_rename_src = true;
        }
    }
    dirty
}

fn has_dirty_touched_files(
    touched: &[PathBuf],
    repo_cache: &mut HashMap<PathBuf, Option<HashSet<PathBuf>>>,
) -> bool {
    for file in touched {
        let mut dir = file.clone();
        if !dir.is_dir() {
            let Some(parent) = dir.parent() else {
                continue;
            };
            dir = parent.to_path_buf();
        }
        if !dir.is_dir() {
            continue;
        }
        let norm_dir = normalize_compare_path(&dir);
        let dirty_opt = if let Some(cached) = repo_cache.get(&norm_dir) {
            cached.clone()
        } else {
            let top = run_git_capture(&norm_dir, &["rev-parse", "--show-toplevel"])
                .and_then(|b| String::from_utf8(b).ok())
                .map(|s| normalize_compare_path(Path::new(s.trim())));
            let loaded = top.and_then(|repo_root| {
                if let Some(existing) = repo_cache.get(&repo_root) {
                    return existing.clone();
                }
                let set = run_git_capture(
                    &repo_root,
                    &["--no-optional-locks", "status", "--porcelain=v1", "-z", "-uall"],
                )
                .map(|out| parse_porcelain_zero_paths(&out, &repo_root));
                repo_cache.insert(repo_root, set.clone());
                set
            });
            repo_cache.insert(norm_dir, loaded.clone());
            loaded
        };
        if dirty_opt.is_some_and(|set| set.contains(file)) {
            return true;
        }
    }
    false
}

fn is_assistant_task_live(task: &AgyAssistantRawTask, now_ms: i64) -> bool {
    if task.status == "starting" {
        if let Some(started_ms) = task.started_at_ms {
            if now_ms.saturating_sub(started_ms) < 10_000 {
                return true;
            }
        }
    }
    let has_recorded_pid = task.worker_pid.unwrap_or(0) > 0 || task.pid.unwrap_or(0) > 0;
    if !has_recorded_pid {
        return task
            .started_at_ms
            .is_none_or(|started_ms| now_ms.saturating_sub(started_ms) < HOLD_LIMIT_MS);
    }
    task.worker_pid.is_some_and(is_process_alive) || task.pid.is_some_and(is_process_alive)
}

fn is_process_alive(pid: i64) -> bool {
    if pid <= 0 || pid > i32::MAX as i64 {
        return false;
    }
    #[cfg(unix)]
    unsafe {
        if libc::kill(pid as libc::pid_t, 0) == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    unsafe {
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(
                desired_access: u32,
                inherit_handle: i32,
                process_id: u32,
            ) -> *mut std::ffi::c_void;
            fn GetExitCodeProcess(
                process: *mut std::ffi::c_void,
                exit_code: *mut u32,
            ) -> i32;
            fn CloseHandle(object: *mut std::ffi::c_void) -> i32;
        }
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
        if handle.is_null() {
            return std::io::Error::last_os_error().raw_os_error() == Some(5);
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE;
        let _ = CloseHandle(handle);
        ok
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

fn is_auxiliary_agy_agent(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "coordinator"
        || lower == "monitor"
        || lower.starts_with("monitor-")
        || lower == "narrator"
        || lower.starts_with("narrator-")
}

fn open_sqlite_readonly(path: &Path) -> Option<Connection> {
    match Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(conn) => {
            let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
            Some(conn)
        }
        Err(_) => {
            let encoded = path
                .to_string_lossy()
                .replace('%', "%25")
                .replace('?', "%3f")
                .replace('#', "%23");
            let uri = format!("file:{encoded}?immutable=1");
            Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_URI
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .ok()
        }
    }
}

fn call_args(call: &Value) -> Option<&Value> {
    call.get("args").or_else(|| call.get("arguments"))
}

/// Antigravity encodes tool arguments as JSON text; decodes them when they are.
fn arg_value(value: &Value) -> Value {
    if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        if trimmed.starts_with('"')
            || trimmed.starts_with('{')
            || trimmed.starts_with('[')
            || trimmed == "true"
            || trimmed == "false"
        {
            if let Ok(decoded) = serde_json::from_str::<Value>(trimmed) {
                return decoded;
            }
        }
    }
    value.clone()
}

fn arg_string(args: Option<&Value>, key: &str) -> Option<String> {
    arg_value(args?.get(key)?).as_str().map(str::to_string)
}

fn arg_bool(value: Option<&Value>) -> bool {
    match value.map(arg_value) {
        Some(Value::Bool(b)) => b,
        Some(Value::String(s)) => s == "true",
        _ => false,
    }
}

/// Port of `antigravityToolActivity`.
fn antigravity_tool_activity(call: &Value) -> Option<String> {
    let name = call.get("name").and_then(Value::as_str).filter(|n| !n.is_empty())?;
    let args = call_args(call);
    for key in ["toolSummary", "toolAction", "Description"] {
        if let Some(summary) = arg_string(args, key).as_deref().and_then(flattened) {
            return Some(summary);
        }
    }
    if name == "invoke_subagent" {
        if let Some(role) = arg_string(args, "Role").as_deref().and_then(flattened) {
            return Some(format!("Subagent · {role}"));
        }
    }
    if name == "schedule" {
        if let Some(prompt) = arg_string(args, "Prompt").as_deref().and_then(flattened) {
            return Some(format!("Schedule · {prompt}"));
        }
    }
    let path = ["Path", "TargetFile", "AbsolutePath", "DirectoryPath", "SearchPath"]
        .iter()
        .find_map(|k| arg_string(args, k).filter(|p| !p.is_empty()));
    if let Some(path) = path {
        let file = workspace_basename(&path).unwrap_or(&path).to_string();
        return Some(match name {
            "read_file" | "view_file" | "view_file_outline" | "view_code_item" => format!("Read {file}"),
            "edit_file" | "replace_file_content" | "multi_replace_file_content" => format!("Edit {file}"),
            "write_file" | "write_to_file" => format!("Write {file}"),
            "list_dir" => format!("List {file}"),
            "grep_search" | "find_by_name" => {
                match arg_string(args, "Query").or_else(|| arg_string(args, "Pattern")).as_deref().and_then(flattened) {
                    Some(query) => format!("Search {query} in {file}"),
                    None => format!("Search {file}"),
                }
            }
            other => format!("{other} {file}"),
        });
    }
    for (key, verb) in [
        ("CommandLine", "Run"),
        ("Query", "Search"),
        ("query", "Search"),
        ("Pattern", "Find"),
        ("Url", "Read"),
        ("url", "Read"),
    ] {
        if let Some(line) = arg_string(args, key).and_then(|v| v.lines().next().and_then(flattened)) {
            return Some(format!("{verb} {line}"));
        }
    }
    None
}

fn antigravity_call_pauses_for_user(call: &Value) -> bool {
    if call.get("name").and_then(Value::as_str) == Some("ask_question") {
        return true;
    }
    let metadata = call_args(call).and_then(|a| a.get("ArtifactMetadata")).map(arg_value);
    arg_bool(metadata.as_ref().and_then(|m| m.get("RequestFeedback")))
}

/// Port of `antigravityPausesForUser`.
#[cfg(test)]
fn antigravity_pauses_for_user(calls: &[Value]) -> bool {
    calls.iter().any(antigravity_call_pauses_for_user)
}

/// Port of `antigravityUserInput`.
fn antigravity_user_input(calls: &[Value]) -> Option<String> {
    let mut texts = Vec::new();
    for call in calls {
        let name = call.get("name").and_then(Value::as_str).unwrap_or("");
        let args = call_args(call);
        let metadata = args.and_then(|a| a.get("ArtifactMetadata")).map(arg_value);
        if name == "ask_question" {
            let questions: Vec<String> = args
                .and_then(|a| a.get("questions"))
                .map(arg_value)
                .and_then(|q| q.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|q| q.get("question").map(arg_value).and_then(|v| v.as_str().map(str::to_string)))
                .collect();
            texts.push(if questions.is_empty() { "等待你的回答".to_string() } else { questions.join(" ") });
        } else if arg_bool(metadata.as_ref().and_then(|m| m.get("RequestFeedback"))) {
            let summary = metadata
                .as_ref()
                .and_then(|m| m.get("Summary"))
                .map(arg_value)
                .and_then(|v| v.as_str().map(str::to_string))
                .and_then(|s| reply_summary(&s));
            if let Some(summary) = summary {
                texts.push(summary);
            } else if let Some(path) = arg_string(args, "Path").or_else(|| arg_string(args, "TargetFile")) {
                texts.push(format!("Review {}", workspace_basename(&path).unwrap_or(&path)));
            } else {
                texts.push("等待你确认".to_string());
            }
        } else if name == "notify_user" {
            if let Some(message) = arg_string(args, "Message").and_then(|m| reply_summary(&m)) {
                texts.push(message);
            }
        }
    }
    (!texts.is_empty()).then(|| texts.join(" · ")).as_deref().and_then(flattened)
}

/// Port of `antigravityHumanText`.
fn antigravity_human_text(text: Option<&str>) -> Option<String> {
    let text = text?;
    let body = if let Some(start) = text.find("<USER_REQUEST>") {
        let after = &text[start + "<USER_REQUEST>".len()..];
        after.find("</USER_REQUEST>").map_or(after, |end| &after[..end])
    } else if text.trim_start().starts_with('<') {
        return None;
    } else {
        text
    };
    flattened(body.trim())
}

// ---------------------------------------------------------------------------
// Codex rollout readers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct CodexTurnState {
    running: bool,
    started_at_ms: Option<i64>,
    activity: Option<String>,
    last_event_ms: Option<i64>,
}

#[derive(Debug, Clone, Default)]
struct CodexTurnProgress {
    offset: u64,
    state: CodexTurnState,
}

impl HasOffset for CodexTurnProgress {
    fn set_offset(&mut self, offset: u64) {
        self.offset = offset;
    }
}

enum CodexTurnEvent {
    Started(Option<i64>),
    Ended,
    Note(String),
}

fn codex_turn_event(line: &str) -> Option<CodexTurnEvent> {
    const MARKERS: [&str; 4] = ["\"task_started\"", "\"task_complete\"", "\"turn_aborted\"", "\"commentary\""];
    if !MARKERS.iter().any(|m| line.contains(m)) {
        return None;
    }
    let entry: Value = serde_json::from_str(line).ok()?;
    if entry.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = entry.get("payload")?;
    match payload.get("type").and_then(Value::as_str)? {
        "task_started" => Some(CodexTurnEvent::Started(
            entry.get("timestamp").and_then(Value::as_str).and_then(parse_timestamp_ms),
        )),
        "task_complete" | "turn_aborted" => Some(CodexTurnEvent::Ended),
        "item_completed" => {
            // Codex marks the messages it writes while working as commentary.
            let item = payload.get("item")?;
            if item.get("type").and_then(Value::as_str) != Some("AgentMessage")
                || item.get("phase").and_then(Value::as_str) != Some("commentary")
            {
                return None;
            }
            reply_summary_opt(codex_text_blocks(item.get("content")).as_deref()).map(CodexTurnEvent::Note)
        }
        _ => None,
    }
}

/// Codex labels text blocks `Text` in its own items and `text` in model messages.
fn codex_text_blocks(content: Option<&Value>) -> Option<String> {
    let texts: Vec<&str> = content?
        .as_array()?
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str).is_some_and(|t| t.eq_ignore_ascii_case("text")))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

/// Prompt, reply and duration of the latest Codex turn.
#[derive(Debug, Clone, Default)]
struct CodexPreview {
    prompt: Option<String>,
    reply: Option<String>,
    duration_ms: Option<i64>,
    started_ms: Option<i64>,
}

impl CodexPreview {
    fn apply(&mut self, line: &str) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if entry.get("type").and_then(Value::as_str) != Some("event_msg") {
            return;
        }
        let Some(payload) = entry.get("payload") else {
            return;
        };
        let ts = entry.get("timestamp").and_then(Value::as_str).and_then(parse_timestamp_ms);
        match payload.get("type").and_then(Value::as_str).unwrap_or("") {
            "task_started" => {
                *self = CodexPreview { started_ms: ts, ..CodexPreview::default() };
            }
            "user_message" => {
                if let Some(prompt) = codex_human_text(payload.get("message").and_then(Value::as_str)) {
                    self.prompt = Some(prompt);
                }
            }
            "agent_message" => {
                if let Some(reply) = reply_summary_opt(payload.get("message").and_then(Value::as_str)) {
                    self.reply = Some(reply);
                }
            }
            "task_complete" => {
                if let Some(reply) = reply_summary_opt(payload.get("last_agent_message").and_then(Value::as_str)) {
                    self.reply = Some(reply);
                }
                self.duration_ms = payload
                    .get("duration_ms")
                    .and_then(Value::as_i64)
                    .or_else(|| match (self.started_ms, ts) {
                        (Some(s), Some(e)) if e >= s => Some(e - s),
                        _ => None,
                    });
            }
            _ => {}
        }
    }
}

/// Port of `codexHumanText`: Codex wraps attachments around the request and
/// sends replies to its own questions as XML.
fn codex_human_text(text: Option<&str>) -> Option<String> {
    let mut text = text?;
    if let Some(i) = text.find("## My request:") {
        text = &text[i + "## My request:".len()..];
    }
    let trimmed = text.trim();
    if trimmed.starts_with('<') || trimmed.starts_with('#') {
        return None;
    }
    flattened(trimmed)
}

/// Extracts per-thread user activity timestamps (`["local","<id>"]` -> epoch ms)
/// from `electron-persisted-atom-state.thread-user-activity-times-v1`.
fn codex_activity_times(json: &Value) -> HashMap<String, i64> {
    let mut times = HashMap::new();
    let Some(map) = json
        .get("electron-persisted-atom-state")
        .and_then(|v| v.get("thread-user-activity-times-v1"))
        .and_then(Value::as_object)
    else {
        return times;
    };
    for (raw_key, val) in map {
        let Some(at_ms) = val.as_i64() else {
            continue;
        };
        if let Ok(pair) = serde_json::from_str::<Vec<String>>(raw_key) {
            if pair.len() == 2 && pair[0].starts_with("local") {
                times.insert(pair[1].clone(), at_ms);
            }
        }
    }
    times
}

fn codex_db_unread_ids(conn: &Connection) -> Option<HashSet<String>> {
    let cols = column_names(conn, "thread_read_receipts");
    if !cols.contains("thread_id") || !cols.contains("first_unread_turn") {
        return None;
    }
    let mut stmt = conn
        .prepare(
            "SELECT thread_id FROM thread_read_receipts \
             WHERE first_unread_turn IS NOT NULL AND first_unread_turn != ''",
        )
        .ok()?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .ok()?;
    let ids = rows
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    Some(ids)
}

/// Thread IDs Codex Desktop lists as unread for local hosts. With a known
/// identity only that identity's list counts, as on macOS.
fn codex_unread_ids(json: &Value, identity: Option<&str>) -> HashSet<String> {
    let mut ids = HashSet::new();
    let Some(identities) = json
        .get("electron-thread-read-state-v1")
        .and_then(|v| v.get("unreadByIdentity"))
        .and_then(Value::as_object)
    else {
        return ids;
    };
    let hosts: Vec<&Value> = match identity {
        Some(key) => identities.get(key).into_iter().collect(),
        None => identities.values().collect(),
    };
    for hosts in hosts.into_iter().filter_map(Value::as_object) {
        for (host, list) in hosts {
            if !host.starts_with("local:") {
                continue;
            }
            for id in list.as_array().into_iter().flatten().filter_map(Value::as_str) {
                ids.insert(id.to_string());
            }
        }
    }
    ids
}

/// Codex Desktop keys ChatGPT sign-ins by
/// `sha256(JSON.stringify(["chatgpt", accountId, userId]))`.
fn codex_identity_key(auth: &Value) -> Option<String> {
    let tokens = auth.get("tokens")?;
    let id_token = tokens.get("id_token")?.as_str()?;
    let payload = id_token.split('.').nth(1)?;
    let claims: Value = serde_json::from_slice(&base64url_decode(payload)?).ok()?;
    let auth_claims = claims.get("https://api.openai.com/auth");
    let account = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .or_else(|| auth_claims?.get("chatgpt_account_id")?.as_str())?;
    let user = auth_claims
        .and_then(|a| a.get("chatgpt_user_id").or_else(|| a.get("user_id")))
        .and_then(Value::as_str)?;
    let identity = serde_json::to_string(&["chatgpt", account, user]).ok()?;
    Some(sha256_hex(identity.as_bytes()))
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0;
    for c in input.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => return None,
        } as u32;
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(value);
        }
    }
    h.iter().map(|v| format!("{v:08x}")).collect()
}

fn codex_thread_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CodexThread> {
    let name: Option<String> = row.get(1).ok().flatten();
    let first_prompt: Option<String> = row.get(2).ok().flatten();
    Ok(CodexThread {
        id: row.get(0)?,
        title: name
            .as_deref()
            .and_then(flattened)
            .or_else(|| first_prompt.as_deref().and_then(flattened)),
        cwd: row.get::<_, Option<String>>(3).ok().flatten().filter(|s| !s.trim().is_empty()),
        rollout_path: row.get(4).ok().flatten(),
        updated_at_ms: row.get::<_, Option<i64>>(5).ok().flatten().unwrap_or(0),
    })
}

fn newest_codex_state_db(root: &Path) -> Option<PathBuf> {
    fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let version = path
                .file_name()?
                .to_str()?
                .strip_prefix("state_")?
                .strip_suffix(".sqlite")?
                .parse::<u64>()
                .ok()?;
            Some((version, path))
        })
        .max_by_key(|(version, _)| *version)
        .map(|(_, path)| path)
}

// ---------------------------------------------------------------------------
// File helpers
// ---------------------------------------------------------------------------

trait HasOffset {
    fn set_offset(&mut self, offset: u64);
}

/// Applies the complete lines appended after `offset`. A line still being
/// written is read again once it ends.
fn advance_lines<T: HasOffset>(path: &Path, offset: u64, len: u64, known: T, mut apply: impl FnMut(&mut T, &str)) -> T {
    let mut next = known;
    let Ok(mut file) = File::open(path) else {
        return next;
    };
    let mut appended = vec![0u8; (len - offset) as usize];
    if file.seek(SeekFrom::Start(offset)).is_err() || file.read_exact(&mut appended).is_err() {
        return next;
    }
    let Some(last_newline) = appended.iter().rposition(|&b| b == b'\n') else {
        return next;
    };
    for raw in appended[..last_newline].split(|&b| b == b'\n') {
        if let Ok(line) = std::str::from_utf8(raw) {
            let line = line.trim();
            if !line.is_empty() {
                apply(&mut next, line);
            }
        }
    }
    next.set_offset(offset + last_newline as u64 + 1);
    next
}

/// Visits complete lines from the end of the file backward until `visit`
/// returns true or `MAX_SCAN_BYTES` were read. Returns the offset just past
/// the last complete line, for later incremental reads.
fn scan_backward(path: &Path, len: u64, mut visit: impl FnMut(&str) -> bool) -> u64 {
    let Ok(mut file) = File::open(path) else {
        return len;
    };
    const CHUNK: u64 = 256 * 1024;
    let floor = len.saturating_sub(MAX_SCAN_BYTES);
    let mut end = len;
    let mut carry: Vec<u8> = Vec::new();
    let mut offset = len;
    let mut first_chunk = true;
    while end > floor {
        let start = end.saturating_sub(CHUNK).max(floor);
        let mut chunk = vec![0u8; (end - start) as usize];
        if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut chunk).is_err() {
            break;
        }
        chunk.extend_from_slice(&carry);
        // The first segment may continue in the previous chunk; keep it for later.
        let split = if start > floor {
            chunk.iter().position(|&b| b == b'\n').map_or(chunk.len(), |p| p + 1)
        } else {
            0
        };
        carry = chunk[..split].to_vec();
        let mut lines: Vec<&[u8]> = chunk[split..].split(|&b| b == b'\n').collect();
        if first_chunk {
            first_chunk = false;
            let tail = lines.pop().unwrap_or(&[]);
            offset = len - tail.len() as u64;
        }
        for raw in lines.iter().rev() {
            let Ok(line) = std::str::from_utf8(raw) else { continue };
            let line = line.trim();
            if !line.is_empty() && visit(line) {
                return offset;
            }
        }
        end = start;
    }
    offset
}

fn line_timestamp_ms(line: &str) -> Option<i64> {
    let entry: Value = serde_json::from_str(line).ok()?;
    entry
        .get("timestamp")
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(parse_timestamp_ms)))
}

fn column_names(conn: &Connection, table: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    if let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) {
        if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) {
            names.extend(rows.flatten());
        }
    }
    names
}

fn stamp_from_meta(meta: &fs::Metadata) -> FileStamp {
    let duration = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    let modified_ms = duration.map(|d| d.as_millis() as i64).unwrap_or(0);
    let modified_ns = duration.map(|d| d.subsec_nanos()).unwrap_or(0);
    FileStamp {
        modified_ms,
        modified_ns,
        len: meta.len(),
    }
}

#[cfg(windows)]
fn query_path_stamp_windows(path: &Path) -> Option<(FileStamp, bool /* is_dir */)> {
    use std::os::windows::ffi::OsStrExt;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const WINDOWS_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Win32FileAttributeData {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        file_size_high: u32,
        file_size_low: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileAttributesExW(
            file_name: *const u16,
            info_level_id: i32,
            file_information: *mut Win32FileAttributeData,
        ) -> i32;
    }

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return None;
    }
    wide.push(0);
    let mut data = Win32FileAttributeData::default();
    let ok = unsafe { GetFileAttributesExW(wide.as_ptr(), 0, &mut data) };
    if ok == 0 {
        return None;
    }
    if (data.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        let meta = fs::metadata(path).ok()?;
        return Some((stamp_from_meta(&meta), meta.is_dir()));
    }
    let ticks = ((data.last_write_time.high as u64) << 32) | (data.last_write_time.low as u64);
    let (modified_ms, modified_ns) = match ticks.checked_sub(WINDOWS_EPOCH_TICKS) {
        Some(unix_ticks) => (
            (unix_ticks / 10_000) as i64,
            ((unix_ticks % 10_000_000) * 100) as u32,
        ),
        None => (0, 0),
    };
    let len = ((data.file_size_high as u64) << 32) | (data.file_size_low as u64);
    let is_dir = (data.file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
    Some((
        FileStamp {
            modified_ms,
            modified_ns,
            len,
        },
        is_dir,
    ))
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    #[cfg(windows)]
    {
        return query_path_stamp_windows(path).map(|(s, _)| s);
    }
    #[cfg(not(windows))]
    {
        let meta = fs::metadata(path).ok()?;
        Some(stamp_from_meta(&meta))
    }
}

fn file_stamp_if_file(path: &Path) -> Option<FileStamp> {
    #[cfg(windows)]
    {
        return query_path_stamp_windows(path).and_then(|(s, is_dir)| (!is_dir).then_some(s));
    }
    #[cfg(not(windows))]
    {
        let meta = fs::metadata(path).ok()?;
        meta.is_file().then(|| stamp_from_meta(&meta))
    }
}

fn dir_stamp(path: &Path) -> Option<FileStamp> {
    #[cfg(windows)]
    {
        return query_path_stamp_windows(path).and_then(|(s, is_dir)| is_dir.then_some(s));
    }
    #[cfg(not(windows))]
    {
        let meta = fs::metadata(path).ok()?;
        meta.is_dir().then(|| stamp_from_meta(&meta))
    }
}

fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

fn real_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn sqlite_change_counter(path: &Path) -> Option<u32> {
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; 28];
    file.read_exact(&mut header).ok()?;
    Some(u32::from_be_bytes([
        header[24], header[25], header[26], header[27],
    ]))
}

fn shm_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-shm");
    PathBuf::from(os)
}

fn sqlite_wal_signature(db_path: &Path) -> Option<[u8; 48]> {
    let shm_path = shm_path_for(db_path);
    if let Ok(mut file) = File::open(&shm_path) {
        let mut hdr = [0u8; 48];
        if file.read_exact(&mut hdr).is_ok() {
            return Some(hdr);
        }
    }
    let wal_path = wal_path_for(db_path);
    let mut file = File::open(&wal_path).ok()?;
    let len = file.metadata().ok()?.len();
    if len < 32 {
        return None;
    }
    let mut sig = [0u8; 48];
    file.read_exact(&mut sig[..32]).ok()?;
    if len >= 48 {
        file.seek(SeekFrom::End(-16)).ok()?;
        file.read_exact(&mut sig[32..48]).ok()?;
    }
    Some(sig)
}

fn sqlite_needs_post_tick_verify(db_stamp: &FileStamp, wal_stamp: Option<&FileStamp>) -> bool {
    let latest_mtime = db_stamp
        .modified_ms
        .max(wal_stamp.map_or(0, |s| s.modified_ms));
    let real_now = real_now_ms();
    latest_mtime == 0
        || latest_mtime > real_now
        || real_now.saturating_sub(latest_mtime) <= SQLITE_RECENT_WRITE_GUARD_MS
}

#[allow(clippy::too_many_arguments)]
fn sqlite_db_cache_valid(
    db_path: &Path,
    db_stamp: &FileStamp,
    wal_stamp: Option<&FileStamp>,
    cached_db_stamp: &FileStamp,
    cached_wal_stamp: Option<&FileStamp>,
    cached_change_counter: Option<u32>,
    cached_wal_sig: Option<&[u8; 48]>,
    needs_post_tick_verify: &mut bool,
) -> bool {
    if db_stamp != cached_db_stamp || wal_stamp != cached_wal_stamp {
        return false;
    }
    let in_guard_window = sqlite_needs_post_tick_verify(db_stamp, wal_stamp);
    if !in_guard_window && !*needs_post_tick_verify {
        return true;
    }
    let header_matches = if wal_stamp.is_some_and(|w| w.len > 0) {
        cached_wal_sig.is_some()
            && sqlite_wal_signature(db_path).as_ref() == cached_wal_sig
            && cached_change_counter.is_some()
            && sqlite_change_counter(db_path) == cached_change_counter
    } else {
        cached_change_counter.is_some()
            && sqlite_change_counter(db_path) == cached_change_counter
    };
    if header_matches && !in_guard_window {
        *needs_post_tick_verify = false;
    }
    header_matches
}

/// Parses Antigravity SQLite dates (`2026-11-06 15:00:00.123`, UTC), RFC 3339 and epoch numbers.
fn parse_timestamp_ms(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = if let Ok(num) = trimmed.parse::<i64>() {
        Some(if num > 10_000_000_000 { num } else { num * 1000 })
    } else if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        Some(dt.timestamp_millis())
    } else {
        let normalized = trimmed.replacen(' ', "T", 1);
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&normalized) {
            Some(dt.timestamp_millis())
        } else {
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"]
                .into_iter()
                .find_map(|format| {
                    chrono::NaiveDateTime::parse_from_str(&normalized, format)
                        .ok()
                        .map(|naive| naive.and_utc().timestamp_millis())
                })
        }
    };
    parsed.filter(|&ms| ms > 0)
}

/// Resolves a side-question conversation ID to its owning root conversation
/// via `conversation_parents` so desktop navigation opens the parent session.
pub fn resolve_antigravity_navigation_id(antigravity_root: &Path, conversation_id: &str) -> String {
    let db_path = antigravity_root.join("conversation_summaries.db");
    let Some(conn) = open_sqlite_readonly(&db_path) else {
        return conversation_id.to_string();
    };
    let cols = column_names(&conn, "conversation_parents");
    if !(cols.contains("conversation_id") && cols.contains("parent_id")) {
        return conversation_id.to_string();
    }
    let mut current = conversation_id.to_string();
    let mut visited = HashSet::new();
    visited.insert(current.clone());
    for _ in 0..16 {
        let next = conn
            .query_row(
                "SELECT parent_id FROM conversation_parents WHERE conversation_id = ?1 LIMIT 1",
                [&current],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let Some(parent) = next else {
            break;
        };
        if !visited.insert(parent.clone()) {
            break;
        }
        current = parent;
    }
    current
}

fn format_side_question_title(side_title: Option<&str>, parent_title: Option<&str>) -> String {
    if let Some(side) = side_title.map(str::trim).filter(|s| !s.is_empty()) {
        return if side.starts_with("Side · ") {
            side.to_string()
        } else {
            format!("Side · {side}")
        };
    }
    if let Some(parent) = parent_title.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("Side · {parent}");
    }
    "Side Question".to_string()
}

fn parse_pbtxt_annotation(text: &str) -> PbtxtAnnotation {
    let mut result = PbtxtAnnotation::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("title:") && result.title.is_none() {
            result.title = parse_pbtxt_quoted_after(line, "title:")
                .as_deref()
                .and_then(flattened);
        } else if line.starts_with("marked_as_unread:") {
            result.marked_as_unread = line.ends_with("true");
        } else if line.starts_with("archived:") {
            result.archived = line.ends_with("true");
        }
    }
    if result.title.is_none() {
        result.title = parse_pbtxt_quoted_after(text, "title:")
            .as_deref()
            .and_then(flattened);
    }
    if !result.marked_as_unread && text.contains("marked_as_unread:true") {
        result.marked_as_unread = true;
    }
    if !result.archived && text.contains("archived:true") {
        result.archived = true;
    }
    // `last_user_view_time { seconds: 1 nanos: 2 }`, on one line or several.
    let block = text
        .find("last_user_view_time")
        .and_then(|start| {
            let rest = &text[start..];
            let open = rest.find('{')?;
            let close = rest[open..].find('}')?;
            Some(&rest[open + 1..open + close])
        })
        .unwrap_or("");
    let tokens: Vec<&str> = block
        .split(|c: char| c.is_whitespace() || c == ':')
        .filter(|t| !t.is_empty())
        .collect();
    let value = |key: &str| {
        tokens
            .windows(2)
            .find(|w| w[0] == key)
            .and_then(|w| w[1].parse::<i64>().ok())
    };
    if let Some(seconds) = value("seconds") {
        let nanos = value("nanos").unwrap_or(0);
        result.last_user_view_s = Some(seconds);
        result.last_user_view_ms = Some(seconds * 1000 + nanos / 1_000_000);
    }

    let mut seen_side_ids = HashSet::new();
    let mut rest = text;
    while let Some(pos) = rest.find("side_question_cascade_ids") {
        rest = &rest[pos + "side_question_cascade_ids".len()..];
        if let Some((side_id, after)) = parse_pbtxt_first_quoted(rest) {
            let trimmed = side_id.trim();
            if !trimmed.is_empty() && seen_side_ids.insert(trimmed.to_string()) {
                result.side_question_cascade_ids.push(trimmed.to_string());
            }
            rest = after;
        } else {
            break;
        }
    }

    let mut title_rest = text;
    while let Some(pos) = title_rest.find("side_question_titles") {
        title_rest = &title_rest[pos + "side_question_titles".len()..];
        let Some(open) = title_rest.find('{') else {
            break;
        };
        let Some(close_rel) = title_rest[open..].find('}') else {
            break;
        };
        let inner = &title_rest[open + 1..open + close_rel];
        if let (Some(key), Some(val)) = (
            parse_pbtxt_quoted_after(inner, "key"),
            parse_pbtxt_quoted_after(inner, "value").as_deref().and_then(flattened),
        ) {
            let trimmed_key = key.trim();
            if !trimmed_key.is_empty() {
                result.side_question_titles.insert(trimmed_key.to_string(), val);
            }
        }
        title_rest = &title_rest[open + close_rel + 1..];
    }
    result
}

fn parse_pbtxt_quoted_after(text: &str, key: &str) -> Option<String> {
    let pos = text.find(key)?;
    parse_pbtxt_first_quoted(&text[pos + key.len()..]).map(|(s, _)| s)
}

fn parse_pbtxt_first_quoted(text: &str) -> Option<(String, &str)> {
    let start = text.find('"')?;
    let mut bytes = Vec::new();
    let raw = &text[start + 1..];
    let mut i = 0;
    let raw_bytes = raw.as_bytes();
    while i < raw_bytes.len() {
        let b = raw_bytes[i];
        i += 1;
        if b == b'"' {
            let decoded = String::from_utf8(bytes).ok()?;
            return Some((decoded, &raw[i..]));
        }
        if b != b'\\' {
            bytes.push(b);
            continue;
        }
        if i >= raw_bytes.len() {
            break;
        }
        let esc = raw_bytes[i];
        i += 1;
        match esc {
            b'n' => bytes.push(b'\n'),
            b'r' => bytes.push(b'\r'),
            b't' => bytes.push(b'\t'),
            b'0'..=b'7' => {
                let mut value = (esc - b'0') as u32;
                for _ in 0..2 {
                    if i < raw_bytes.len() && (b'0'..=b'7').contains(&raw_bytes[i]) {
                        value = value * 8 + (raw_bytes[i] - b'0') as u32;
                        i += 1;
                    } else {
                        break;
                    }
                }
                bytes.push(value as u8);
            }
            other => bytes.push(other),
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

fn reply_summary_opt(markdown: Option<&str>) -> Option<String> {
    markdown.and_then(reply_summary)
}

/// Port of `replySummary`: reduces Markdown to its opening text, dropping code
/// blocks, table rules, and heading, list, quote, emphasis and link markup.
fn reply_summary(markdown: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut length = 0;
    let mut in_code = false;
    for raw in markdown.split('\n') {
        let mut line = raw.trim().to_string();
        if line.starts_with("```") || line.starts_with("~~~") {
            in_code = !in_code;
            continue;
        }
        if in_code || line.is_empty() || line.chars().all(|c| "|-:+ ".contains(c)) {
            continue;
        }
        while line.starts_with('#') || line.starts_with('>') {
            line = line[1..].trim().to_string();
        }
        line = strip_list_marker(&line).to_string();
        line = line.replace('|', " ");
        length += line.chars().count();
        lines.push(line);
        if length > MAX_TEXT_CHARS {
            break;
        }
    }
    let mut text = strip_links(&lines.join(" "));
    for markup in ["**", "__", "`"] {
        text = text.replace(markup, "");
    }
    flattened(&text)
}

fn strip_list_marker(line: &str) -> &str {
    let bytes = line.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'-' | b'*' | b'+') && bytes[1].is_ascii_whitespace() {
        return line[1..].trim_start();
    }
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0
        && bytes.len() > digits + 1
        && matches!(bytes[digits], b'.' | b')')
        && bytes[digits + 1].is_ascii_whitespace()
    {
        return line[digits + 1..].trim_start();
    }
    line
}

/// `[text](url)` → `text`.
fn strip_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let Some(close) = rest[open..].find("](").map(|i| open + i) else {
            break;
        };
        let Some(end) = rest[close + 2..].find(')').map(|i| close + 2 + i) else {
            break;
        };
        if rest[open + 1..close].contains('[') {
            out.push_str(&rest[..open + 1]);
            rest = &rest[open + 1..];
            continue;
        }
        out.push_str(&rest[..open]);
        out.push_str(&rest[open + 1..close]);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Collapses whitespace into one line and limits its length.
fn flattened(raw: &str) -> Option<String> {
    let joined = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.is_empty() {
        return None;
    }
    Some(truncate_chars(&joined, MAX_TEXT_CHARS))
}

fn session_title(title: Option<&str>, fallback_text: Option<&str>, fallback: &str) -> String {
    title
        .and_then(flattened)
        .or_else(|| fallback_text.and_then(flattened))
        .map(|t| truncate_chars(&t, 80))
        .unwrap_or_else(|| fallback.to_string())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", prefix.chars().take(max_chars.saturating_sub(1)).collect::<String>())
    } else {
        prefix
    }
}

fn parse_first_workspace_uri(raw: &str) -> Option<String> {
    let first = serde_json::from_str::<Vec<String>>(raw.trim())
        .ok()
        .and_then(|v| v.into_iter().next())?;
    let first = first.trim();
    if first.is_empty() {
        return None;
    }
    let stripped = first
        .strip_prefix("file:///")
        .or_else(|| first.strip_prefix("file://"))
        .unwrap_or(first);
    let decoded = percent_decode(stripped);
    let path = if cfg!(windows) { decoded.replace('/', "\\") } else { decoded };
    (!path.is_empty()).then_some(path)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(value) = u8::from_str_radix(&input[i + 1..i + 3], 16) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn workspace_basename(path: &str) -> Option<&str> {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// Claude Desktop session, LevelDB, main.log, and transcript readers
// ---------------------------------------------------------------------------

const CLAUDE_UNREAD_KEY: &[u8] = b"_https://claude.ai\x00\x01epitaxy-unread-v1";

fn parse_claude_session_file(path: &Path, stamp: &FileStamp) -> Option<ClaudeSession> {
    let bytes = fs::read(path).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    let id = val
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("local_"))?
        .to_string();
    let starting_since_ms = val.get("pendingFirstStart").and_then(|v| {
        if v.is_null() {
            None
        } else if let Some(n) = v.as_i64() {
            Some(if n > 10_000_000_000 { n } else { n * 1000 })
        } else if let Some(s) = v.as_str() {
            parse_timestamp_ms(s)
        } else if v.as_bool() == Some(true) {
            val.get("lastActivityAt")
                .and_then(Value::as_i64)
                .or(Some(stamp.modified_ms))
        } else {
            Some(stamp.modified_ms)
        }
    });
    let workspace_path = val
        .get("cwd")
        .or_else(|| val.get("projectPath"))
        .or_else(|| val.get("workspacePath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(ClaudeSession {
        id,
        completed_turns: val.get("completedTurns").and_then(Value::as_i64).unwrap_or(0),
        last_focused_at: val.get("lastFocusedAt").and_then(Value::as_i64).unwrap_or(0),
        archived: val.get("isArchived").and_then(Value::as_bool).unwrap_or(false),
        modified_ms: stamp.modified_ms,
        title: val.get("title").and_then(Value::as_str).and_then(flattened),
        workspace_path,
        cli_session_id: val
            .get("cliSessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        last_activity_ms: val.get("lastActivityAt").and_then(Value::as_i64),
        last_turn_edge_ms: val.get("lastTurnEdgeAt").and_then(Value::as_i64),
        starting_since_ms,
    })
}

fn encode_claude_project_dir(workspace_path: &str) -> String {
    workspace_path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn read_claude_main_log(path: &Path, len: u64) -> (ClaudeShownSession, Vec<FocusChange>) {
    let Ok(mut file) = File::open(path) else {
        return (ClaudeShownSession::Unknown, Vec::new());
    };
    let start = len.saturating_sub(CLAUDE_LOG_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return (ClaudeShownSession::Unknown, Vec::new());
    }
    let mut buf = Vec::with_capacity((len - start) as usize);
    if file.read_to_end(&mut buf).is_err() {
        return (ClaudeShownSession::Unknown, Vec::new());
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if start > 0 {
        let _ = lines.next();
    }
    let mut shown = ClaudeShownSession::Unknown;
    let mut changes = Vec::new();
    for line in lines {
        let Some((_, rest)) = line.split_once("LocalSessions.setFocusedSession:") else {
            continue;
        };
        let Some((_, raw_id)) = rest.split_once("sessionId=") else {
            continue;
        };
        let id = raw_id.split_whitespace().next().unwrap_or("").trim();
        let next_session = if id == "null" || id.is_empty() {
            None
        } else {
            Some(id.to_string())
        };
        shown = match &next_session {
            Some(s) => ClaudeShownSession::Session(s.clone()),
            None => ClaudeShownSession::None,
        };
        if let Some(at_ms) = parse_claude_log_timestamp(line) {
            changes.push(FocusChange {
                at_ms,
                session_id: next_session,
            });
        }
    }
    (shown, changes)
}

fn parse_claude_log_timestamp(line: &str) -> Option<i64> {
    use chrono::TimeZone;
    let prefix = line.get(..19)?;
    let naive = chrono::NaiveDateTime::parse_from_str(prefix, "%Y-%m-%d %H:%M:%S").ok()?;
    chrono::Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| chrono::Local.from_local_datetime(&naive).latest())
        .map(|dt| dt.timestamp_millis())
}

// -- Pure-Rust read-only LevelDB + Snappy reader for Chromium Local Storage --

fn read_claude_leveldb_unread(files: &BTreeMap<PathBuf, FileStamp>) -> HashSet<String> {
    let mut best_seq: u64 = 0;
    let mut best_val: Option<Vec<u8>> = None;
    let mut has_entry = false;

    for (path, stamp) in files {
        if stamp.len == 0 || stamp.len > LEVELDB_MAX_FILE_BYTES {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext == "ldb" || ext == "sst" {
            let Ok(data) = fs::read(path) else { continue };
            scan_leveldb_table(&data, CLAUDE_UNREAD_KEY, &mut best_seq, &mut best_val, &mut has_entry);
        } else if ext == "log" {
            let Ok(data) = fs::read(path) else { continue };
            scan_leveldb_log(&data, CLAUDE_UNREAD_KEY, &mut best_seq, &mut best_val, &mut has_entry);
        }
    }

    if !has_entry {
        return HashSet::new();
    }
    let Some(raw) = best_val else {
        return HashSet::new();
    };
    decode_leveldb_unread_value(&raw)
}

fn decode_leveldb_unread_value(raw: &[u8]) -> HashSet<String> {
    let text = match raw.first().copied() {
        Some(0x01) => String::from_utf8(raw[1..].to_vec())
            .unwrap_or_else(|_| raw[1..].iter().map(|&b| b as char).collect()),
        Some(0x00) => {
            let units: Vec<u16> = raw[1..]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => return HashSet::new(),
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return HashSet::new();
    };
    let state = val.get("state").unwrap_or(&val);
    let mut ids = HashSet::new();
    for key in ["unreadIds", "explicitUnreadIds"] {
        if let Some(arr) = state.get(key).and_then(Value::as_array) {
            for item in arr.iter().filter_map(Value::as_str) {
                if !item.is_empty() {
                    ids.insert(item.to_string());
                }
            }
        }
    }
    ids
}

fn read_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut out = 0u64;
    let mut shift = 0u32;
    while *pos < data.len() && shift <= 63 {
        let b = data[*pos];
        *pos += 1;
        out |= ((b & 0x7F) as u64) << shift;
        if b & 0x80 == 0 {
            return Some(out);
        }
        shift += 7;
    }
    None
}

fn read_block_handle(data: &[u8], pos: &mut usize) -> Option<(usize, usize)> {
    let offset = usize::try_from(read_varint(data, pos)?).ok()?;
    let size = usize::try_from(read_varint(data, pos)?).ok()?;
    Some((offset, size))
}

fn read_leveldb_block(data: &[u8], offset: usize, size: usize) -> Option<Vec<u8>> {
    let end = offset.checked_add(size)?;
    if end.checked_add(5)? > data.len() {
        return None;
    }
    let payload = &data[offset..end];
    let compression = data[end];
    match compression {
        0 => Some(payload.to_vec()),
        1 => snappy_decompress(payload),
        _ => None,
    }
}

fn snappy_decompress(input: &[u8]) -> Option<Vec<u8>> {
    let mut pos = 0usize;
    let expected_len = usize::try_from(read_varint(input, &mut pos)?).ok()?;
    if expected_len as u64 > LEVELDB_MAX_FILE_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(expected_len.min(1024 * 1024));
    while pos < input.len() {
        let tag = input[pos];
        pos += 1;
        match tag & 0x03 {
            0 => {
                let len_minus_1 = match (tag >> 2) as usize {
                    n @ 0..=59 => n,
                    n => {
                        let extra = n - 59;
                        if pos + extra > input.len() {
                            return None;
                        }
                        let mut v = 0usize;
                        for shift in 0..extra {
                            v |= (input[pos + shift] as usize) << (shift * 8);
                        }
                        pos += extra;
                        v
                    }
                };
                let lit_len = len_minus_1.checked_add(1)?;
                if pos.checked_add(lit_len)? > input.len() || out.len().checked_add(lit_len)? > expected_len {
                    return None;
                }
                out.extend_from_slice(&input[pos..pos + lit_len]);
                pos += lit_len;
            }
            1 => {
                let copy_len = (((tag >> 2) & 0x07) as usize) + 4;
                if pos >= input.len() {
                    return None;
                }
                let offset = (((tag >> 5) as usize) << 8) | (input[pos] as usize);
                pos += 1;
                snappy_copy_from_out(&mut out, offset, copy_len, expected_len)?;
            }
            2 => {
                let copy_len = ((tag >> 2) as usize) + 1;
                if pos + 2 > input.len() {
                    return None;
                }
                let offset = u16::from_le_bytes([input[pos], input[pos + 1]]) as usize;
                pos += 2;
                snappy_copy_from_out(&mut out, offset, copy_len, expected_len)?;
            }
            _ => {
                let copy_len = ((tag >> 2) as usize) + 1;
                if pos + 4 > input.len() {
                    return None;
                }
                let offset =
                    u32::from_le_bytes([input[pos], input[pos + 1], input[pos + 2], input[pos + 3]]) as usize;
                pos += 4;
                snappy_copy_from_out(&mut out, offset, copy_len, expected_len)?;
            }
        }
    }
    if out.len() != expected_len {
        return None;
    }
    Some(out)
}

fn snappy_copy_from_out(out: &mut Vec<u8>, offset: usize, copy_len: usize, max_len: usize) -> Option<()> {
    if offset == 0 || offset > out.len() || out.len().checked_add(copy_len)? > max_len {
        return None;
    }
    for _ in 0..copy_len {
        let b = out[out.len() - offset];
        out.push(b);
    }
    Some(())
}

fn scan_leveldb_block_entries(block: &[u8], mut on_entry: impl FnMut(&[u8], &[u8]) -> bool) {
    if block.len() < 4 {
        return;
    }
    let restarts = u32::from_le_bytes([
        block[block.len() - 4],
        block[block.len() - 3],
        block[block.len() - 2],
        block[block.len() - 1],
    ]) as usize;
    let restart_bytes = match restarts.checked_mul(4).and_then(|n| n.checked_add(4)) {
        Some(n) if n <= block.len() => n,
        _ => return,
    };
    let limit = block.len() - restart_bytes;
    let mut pos = 0usize;
    let mut prev_key = Vec::new();
    while pos < limit {
        let Some(shared) = read_varint(block, &mut pos).and_then(|v| usize::try_from(v).ok()) else {
            break;
        };
        let Some(unshared) = read_varint(block, &mut pos).and_then(|v| usize::try_from(v).ok()) else {
            break;
        };
        let Some(val_len) = read_varint(block, &mut pos).and_then(|v| usize::try_from(v).ok()) else {
            break;
        };
        if shared > prev_key.len() || pos.saturating_add(unshared).saturating_add(val_len) > limit {
            break;
        }
        prev_key.truncate(shared);
        prev_key.extend_from_slice(&block[pos..pos + unshared]);
        pos += unshared;
        let val = &block[pos..pos + val_len];
        pos += val_len;
        if !on_entry(&prev_key, val) {
            break;
        }
    }
}

fn scan_leveldb_table(
    data: &[u8],
    target_key: &[u8],
    best_seq: &mut u64,
    best_val: &mut Option<Vec<u8>>,
    has_entry: &mut bool,
) {
    if data.len() < 48 {
        return;
    }
    let footer = &data[data.len() - 48..];
    let magic = u64::from_le_bytes([
        footer[40], footer[41], footer[42], footer[43], footer[44], footer[45], footer[46], footer[47],
    ]);
    if magic != LEVELDB_TABLE_MAGIC {
        return;
    }
    let mut fpos = 0usize;
    if read_block_handle(footer, &mut fpos).is_none() {
        return;
    }
    let Some((idx_off, idx_size)) = read_block_handle(footer, &mut fpos) else {
        return;
    };
    let Some(index_block) = read_leveldb_block(data, idx_off, idx_size) else {
        return;
    };

    let mut handles: Vec<(usize, usize)> = Vec::new();
    let mut done_index = false;
    scan_leveldb_block_entries(&index_block, |sep_internal_key, handle_bytes| {
        if done_index {
            return false;
        }
        let mut hpos = 0usize;
        let Some((off, size)) = read_block_handle(handle_bytes, &mut hpos) else {
            return true;
        };
        if sep_internal_key.len() >= 8 {
            let sep_user = &sep_internal_key[..sep_internal_key.len() - 8];
            if sep_user < target_key {
                return true;
            }
            if sep_user > target_key {
                done_index = true;
            }
        }
        handles.push((off, size));
        true
    });

    for (off, size) in handles {
        let Some(block) = read_leveldb_block(data, off, size) else {
            continue;
        };
        scan_leveldb_block_entries(&block, |internal_key, val| {
            if internal_key.len() < 8 {
                return true;
            }
            let user_key = &internal_key[..internal_key.len() - 8];
            if user_key < target_key {
                return true;
            }
            if user_key > target_key {
                return false;
            }
            let tag = u64::from_le_bytes([
                internal_key[internal_key.len() - 8],
                internal_key[internal_key.len() - 7],
                internal_key[internal_key.len() - 6],
                internal_key[internal_key.len() - 5],
                internal_key[internal_key.len() - 4],
                internal_key[internal_key.len() - 3],
                internal_key[internal_key.len() - 2],
                internal_key[internal_key.len() - 1],
            ]);
            let value_type = tag & 0xFF;
            let seq = tag >> 8;
            if !*has_entry || seq >= *best_seq {
                *has_entry = true;
                *best_seq = seq;
                *best_val = (value_type == 1).then(|| val.to_vec());
            }
            true
        });
    }
}

fn scan_leveldb_log(
    data: &[u8],
    target_key: &[u8],
    best_seq: &mut u64,
    best_val: &mut Option<Vec<u8>>,
    has_entry: &mut bool,
) {
    let mut batch: Vec<u8> = Vec::new();
    let mut in_fragment = false;
    for block in data.chunks(LEVELDB_LOG_BLOCK_SIZE) {
        let mut pos = 0usize;
        while pos + 7 <= block.len() {
            let len = u16::from_le_bytes([block[pos + 4], block[pos + 5]]) as usize;
            let rec_type = block[pos + 6];
            pos += 7;
            if rec_type == 0 {
                break;
            }
            if pos + len > block.len() {
                break;
            }
            let payload = &block[pos..pos + len];
            pos += len;
            match rec_type {
                1 => {
                    scan_leveldb_batch(payload, target_key, best_seq, best_val, has_entry);
                    batch.clear();
                    in_fragment = false;
                }
                2 => {
                    batch.clear();
                    batch.extend_from_slice(payload);
                    in_fragment = true;
                }
                3 if in_fragment => {
                    batch.extend_from_slice(payload);
                }
                4 if in_fragment => {
                    batch.extend_from_slice(payload);
                    scan_leveldb_batch(&batch, target_key, best_seq, best_val, has_entry);
                    batch.clear();
                    in_fragment = false;
                }
                _ => {
                    batch.clear();
                    in_fragment = false;
                }
            }
        }
    }
}

fn scan_leveldb_batch(
    batch: &[u8],
    target_key: &[u8],
    best_seq: &mut u64,
    best_val: &mut Option<Vec<u8>>,
    has_entry: &mut bool,
) {
    if batch.len() < 12 {
        return;
    }
    let base_seq = u64::from_le_bytes([
        batch[0], batch[1], batch[2], batch[3], batch[4], batch[5], batch[6], batch[7],
    ]);
    let count = u32::from_le_bytes([batch[8], batch[9], batch[10], batch[11]]) as u64;
    let mut pos = 12usize;
    for index in 0..count {
        if pos >= batch.len() {
            break;
        }
        let kind = batch[pos];
        pos += 1;
        let Some(key_len) = read_varint(batch, &mut pos).and_then(|v| usize::try_from(v).ok()) else {
            break;
        };
        if pos.checked_add(key_len).is_none_or(|end| end > batch.len()) {
            break;
        }
        let key = &batch[pos..pos + key_len];
        pos += key_len;
        let val = if kind == 1 {
            let Some(val_len) = read_varint(batch, &mut pos).and_then(|v| usize::try_from(v).ok()) else {
                break;
            };
            if pos.checked_add(val_len).is_none_or(|end| end > batch.len()) {
                break;
            }
            let v = &batch[pos..pos + val_len];
            pos += val_len;
            Some(v)
        } else if kind == 0 {
            None
        } else {
            break;
        };
        if key == target_key {
            let seq = base_seq.saturating_add(index);
            if !*has_entry || seq >= *best_seq {
                *has_entry = true;
                *best_seq = seq;
                *best_val = val.map(|v| v.to_vec());
            }
        }
    }
}

// -- Claude transcript readers ----------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeTurnStatus {
    Running,
    WaitingForUser,
    Ended,
}

fn classify_claude_turn_line(line: &str) -> Option<ClaudeTurnStatus> {
    let head = line.get(..line.len().min(64)).unwrap_or(line);
    if head.contains("\"type\":\"api-request\"") || head.contains("\"type\": \"api-request\"") {
        return None;
    }
    let entry: Value = serde_json::from_str(line).ok()?;
    if entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || entry.get("isMeta").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let kind = entry.get("type").and_then(Value::as_str)?;
    match kind {
        "user" => {
            if entry.pointer("/origin/kind").and_then(Value::as_str) == Some("task-notification") {
                return None;
            }
            if let Some(text) = claude_content_text(entry.pointer("/message/content")) {
                let trimmed = text.trim();
                if trimmed.starts_with("<task-notification") {
                    return None;
                }
                if trimmed.starts_with("[Request interrupted") || trimmed.starts_with('<') {
                    return Some(ClaudeTurnStatus::Ended);
                }
            }
            Some(ClaudeTurnStatus::Running)
        }
        "assistant" => {
            if entry
                .pointer("/mcpMeta/_meta/claude/endTurn")
                .and_then(Value::as_bool)
                == Some(true)
            {
                return Some(ClaudeTurnStatus::Ended);
            }
            let message = entry.get("message");
            if let Some(blocks) = message.and_then(|m| m.get("content")).and_then(Value::as_array) {
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                        if matches!(name, "AskUserQuestion" | "ExitPlanMode") {
                            return Some(ClaudeTurnStatus::WaitingForUser);
                        }
                    }
                }
            }
            let stop_reason = message
                .and_then(|m| m.get("stop_reason"))
                .and_then(Value::as_str);
            match stop_reason {
                None | Some("tool_use") => Some(ClaudeTurnStatus::Running),
                Some(_) => Some(ClaudeTurnStatus::Ended),
            }
        }
        _ => None,
    }
}

fn claude_is_turn_opener(line: &str) -> bool {
    let head = line.get(..line.len().min(64)).unwrap_or(line);
    if head.contains("\"type\":\"api-request\"") || head.contains("\"type\": \"api-request\"") {
        return false;
    }
    let Ok(entry) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    if entry.get("type").and_then(Value::as_str) != Some("user")
        || entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || entry.get("isMeta").and_then(Value::as_bool) == Some(true)
        || entry.pointer("/origin/kind").and_then(Value::as_str) == Some("task-notification")
    {
        return false;
    }
    let Some(content) = entry.pointer("/message/content") else {
        return false;
    };
    if let Some(arr) = content.as_array() {
        let all_tool_results = !arr.is_empty()
            && arr
                .iter()
                .all(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"));
        if all_tool_results {
            return false;
        }
    }
    if let Some(text) = claude_content_text(Some(content)) {
        if text.trim().starts_with("<task-notification") {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone, Default)]
struct ClaudeActivity {
    started_at_ms: Option<i64>,
    current_step: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ClaudeActivityProgress {
    offset: u64,
    plan_items: Vec<(String, String)>,
    todos: Vec<(String, String)>,
    last_tool: Option<String>,
    last_text: Option<String>,
    state: ClaudeActivity,
}

impl HasOffset for ClaudeActivityProgress {
    fn set_offset(&mut self, offset: u64) {
        self.offset = offset;
    }
}

impl ClaudeActivityProgress {
    fn apply(&mut self, line: &str) {
        let head = line.get(..line.len().min(64)).unwrap_or(line);
        if head.contains("\"type\":\"api-request\"") || head.contains("\"type\": \"api-request\"") {
            return;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || entry.get("isMeta").and_then(Value::as_bool) == Some(true)
        {
            return;
        }
        let ts = entry
            .get("timestamp")
            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(parse_timestamp_ms)));
        match entry.get("type").and_then(Value::as_str) {
            Some("user") => {
                if claude_is_turn_opener(line) {
                    *self = ClaudeActivityProgress {
                        offset: self.offset,
                        state: ClaudeActivity {
                            started_at_ms: ts,
                            current_step: None,
                        },
                        ..ClaudeActivityProgress::default()
                    };
                }
            }
            Some("assistant") => {
                let Some(blocks) = entry.pointer("/message/content").and_then(Value::as_array) else {
                    return;
                };
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(summary) = block.get("text").and_then(Value::as_str).and_then(reply_summary) {
                                self.last_text = Some(summary);
                            }
                        }
                        Some("tool_use") => {
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                            let input = block.get("input");
                            if name == "mcp__ccd_turn__update_plan" {
                                if let Some(input) = input {
                                    apply_ccd_plan_update(&mut self.plan_items, input);
                                }
                            } else if name == "TodoWrite" {
                                if let Some(todos) = input.and_then(|v| v.get("todos")).and_then(Value::as_array) {
                                    self.todos = todos
                                        .iter()
                                        .filter_map(|item| {
                                            let content = item
                                                .get("content")
                                                .and_then(Value::as_str)
                                                .and_then(flattened)?;
                                            let status = item
                                                .get("status")
                                                .and_then(Value::as_str)
                                                .unwrap_or("pending")
                                                .to_string();
                                            Some((content, status))
                                        })
                                        .collect();
                                }
                            } else if !name.starts_with("mcp__ccd_turn__") {
                                if let Some(desc) = claude_tool_activity(name, input) {
                                    self.last_tool = Some(desc);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                self.state.current_step = self
                    .plan_items
                    .iter()
                    .find(|(_, status)| status == "in_progress")
                    .map(|(content, _)| content.clone())
                    .or_else(|| {
                        self.todos
                            .iter()
                            .find(|(_, status)| status == "in_progress")
                            .map(|(content, _)| content.clone())
                    })
                    .or_else(|| self.last_tool.clone())
                    .or_else(|| self.last_text.clone());
            }
            _ => {}
        }
    }
}

fn apply_ccd_plan_update(items: &mut Vec<(String, String)>, input: &Value) {
    if let Some(arr) = input.get("items").and_then(Value::as_array) {
        *items = arr
            .iter()
            .filter_map(|item| {
                let content = item.get("content").and_then(Value::as_str).and_then(flattened)?;
                let status = item
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("pending")
                    .to_string();
                Some((content, status))
            })
            .collect();
        return;
    }
    if input.get("advance").and_then(Value::as_bool) == Some(true) {
        for (_, status) in items.iter_mut() {
            if status == "in_progress" {
                *status = "completed".into();
            }
        }
        if let Some((_, status)) = items.iter_mut().find(|(_, s)| s == "pending") {
            *status = "in_progress".into();
        }
        return;
    }
    if let Some(done) = input.get("done").and_then(Value::as_array) {
        for idx in done.iter().filter_map(Value::as_u64) {
            if let Some((_, status)) = idx.checked_sub(1).and_then(|i| items.get_mut(i as usize)) {
                *status = "completed".into();
            }
        }
    }
    if let Some(start) = input.get("start").and_then(Value::as_u64) {
        if let Some((_, status)) = start.checked_sub(1).and_then(|i| items.get_mut(i as usize)) {
            *status = "in_progress".into();
        }
    }
}

#[derive(Debug, Clone)]
struct ClaudeBackgroundTask {
    started_ms: i64,
    activity: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ClaudeBackgroundProgress {
    offset: u64,
    candidates: HashMap<String, (i64, Option<String>)>,
    pending: HashMap<String, ClaudeBackgroundTask>,
}

impl HasOffset for ClaudeBackgroundProgress {
    fn set_offset(&mut self, offset: u64) {
        self.offset = offset;
    }
}

impl ClaudeBackgroundProgress {
    fn apply(&mut self, line: &str) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let ts = entry
            .get("timestamp")
            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(parse_timestamp_ms)))
            .unwrap_or(0);
        match entry.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let Some(blocks) = entry.pointer("/message/content").and_then(Value::as_array) else {
                    return;
                };
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let Some(tool_id) = block.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                    if matches!(name, "Bash" | "Agent" | "Task" | "Monitor") {
                        let activity = claude_tool_activity(name, block.get("input"));
                        self.candidates.insert(tool_id.to_string(), (ts, activity));
                    }
                }
                if self.candidates.len() > 256 {
                    let mut oldest: Vec<(String, i64)> = self
                        .candidates
                        .iter()
                        .map(|(k, (t, _))| (k.clone(), *t))
                        .collect();
                    oldest.sort_by_key(|(_, t)| *t);
                    for (k, _) in oldest.into_iter().take(self.candidates.len() - 128) {
                        self.candidates.remove(&k);
                    }
                }
            }
            Some("user") => {
                if let Some(blocks) = entry.pointer("/message/content").and_then(Value::as_array) {
                    for block in blocks {
                        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                            let tool_use_id = block.get("tool_use_id").and_then(Value::as_str);
                            let result_text = claude_content_text(block.get("content"));
                            if let Some(text) = result_text.as_deref() {
                                if let Some(rest) = text.strip_prefix("Monitor started (task ") {
                                    let task_id = rest
                                        .split(|c: char| c == ')' || c.is_whitespace() || c == ',')
                                        .next()
                                        .unwrap_or("");
                                    if !task_id.is_empty() {
                                        let (started_ms, activity) = tool_use_id
                                            .and_then(|id| self.candidates.remove(id))
                                            .unwrap_or((ts, None));
                                        self.pending.insert(
                                            task_id.to_string(),
                                            ClaudeBackgroundTask {
                                                started_ms: if started_ms > 0 { started_ms } else { ts },
                                                activity,
                                            },
                                        );
                                    }
                                }
                                if text.contains("Successfully stopped task") {
                                    if let Some(stopped) =
                                        entry.pointer("/toolUseResult/task_id").and_then(Value::as_str)
                                    {
                                        self.pending.remove(stopped);
                                    }
                                }
                                for id in extract_xml_task_ids(text) {
                                    self.pending.remove(id);
                                }
                            }
                            if let Some(tool_result) = entry.get("toolUseResult") {
                                if let Some(bg_id) = tool_result
                                    .get("backgroundTaskId")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    let (started_ms, activity) = tool_use_id
                                        .and_then(|id| self.candidates.remove(id))
                                        .unwrap_or((ts, None));
                                    self.pending.insert(
                                        bg_id.to_string(),
                                        ClaudeBackgroundTask {
                                            started_ms: if started_ms > 0 { started_ms } else { ts },
                                            activity,
                                        },
                                    );
                                } else if tool_result.get("isAsync").and_then(Value::as_bool) == Some(true) {
                                    if let Some(agent_id) = tool_result
                                        .get("agentId")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        let (started_ms, activity) = tool_use_id
                                            .and_then(|id| self.candidates.remove(id))
                                            .unwrap_or((ts, None));
                                        self.pending.insert(
                                            agent_id.to_string(),
                                            ClaudeBackgroundTask {
                                                started_ms: if started_ms > 0 { started_ms } else { ts },
                                                activity,
                                            },
                                        );
                                    }
                                }
                                if let Some(stopped) =
                                    tool_result.get("task_id").and_then(Value::as_str)
                                {
                                    if result_text
                                        .as_deref()
                                        .is_some_and(|t| t.contains("Successfully stopped task"))
                                    {
                                        self.pending.remove(stopped);
                                    }
                                }
                            }
                        } else if let Some(text) = block.get("text").and_then(Value::as_str) {
                            for id in extract_xml_task_ids(text) {
                                self.pending.remove(id);
                            }
                        }
                    }
                } else if let Some(text) = entry.pointer("/message/content").and_then(Value::as_str) {
                    for id in extract_xml_task_ids(text) {
                        self.pending.remove(id);
                    }
                }
            }
            _ => {}
        }
    }
}

fn extract_xml_task_ids(text: &str) -> Vec<&str> {
    let mut ids = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find("<task-id>") {
        let after = &rest[open + "<task-id>".len()..];
        let Some(close) = after.find("</task-id>") else {
            break;
        };
        let id = after[..close].trim();
        if !id.is_empty() && !id.contains('<') && !id.contains('\\') {
            ids.push(id);
        }
        rest = &after[close + "</task-id>".len()..];
    }
    ids
}

#[derive(Debug, Clone, Default)]
struct ClaudePreview {
    prompt: Option<String>,
    reply: Option<String>,
    replied_ms: Option<i64>,
    duration_ms: Option<i64>,
}

impl ClaudePreview {
    fn apply_backward(&mut self, line: &str) -> bool {
        let head = line.get(..line.len().min(64)).unwrap_or(line);
        if head.contains("\"type\":\"api-request\"") || head.contains("\"type\": \"api-request\"") {
            return false;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        if entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || entry.get("isMeta").and_then(Value::as_bool) == Some(true)
            || entry.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        {
            return false;
        }
        let ts = entry
            .get("timestamp")
            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(parse_timestamp_ms)));
        match entry.get("type").and_then(Value::as_str) {
            Some("assistant") if self.reply.is_none() => {
                if let Some(blocks) = entry.pointer("/message/content").and_then(Value::as_array) {
                    let text: String = blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if let Some(summary) = reply_summary(&text) {
                        self.reply = Some(summary);
                        self.replied_ms = ts;
                    } else if let Some(recap) = blocks
                        .iter()
                        .filter(|b| {
                            b.get("type").and_then(Value::as_str) == Some("tool_use")
                                && b.get("name").and_then(Value::as_str) == Some("mcp__ccd_turn__wrap_up")
                        })
                        .filter_map(|b| b.pointer("/input/recap").and_then(Value::as_str))
                        .find_map(reply_summary)
                    {
                        self.reply = Some(recap);
                        self.replied_ms = ts;
                    }
                }
                false
            }
            Some("user") => {
                if entry.pointer("/origin/kind").and_then(Value::as_str) == Some("task-notification") {
                    return false;
                }
                let Some(text) = claude_content_text(entry.pointer("/message/content")) else {
                    return false;
                };
                let trimmed = text.trim();
                if trimmed.is_empty()
                    || trimmed.starts_with('<')
                    || trimmed.starts_with("[Request interrupted")
                {
                    return false;
                }
                if let Some(prompt) = flattened(trimmed) {
                    self.prompt = Some(prompt);
                    if let (Some(start), Some(end)) = (ts, self.replied_ms) {
                        if end >= start {
                            self.duration_ms = Some(end - start);
                        }
                    }
                    return true;
                }
                false
            }
            _ => false,
        }
    }
}

fn claude_content_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(s) = content.as_str() {
        return (!s.trim().is_empty()).then(|| s.to_string());
    }
    let arr = content.as_array()?;
    let parts: Vec<&str> = arr
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn claude_tool_activity(name: &str, input: Option<&Value>) -> Option<String> {
    if let Some(desc) = input
        .and_then(|v| v.get("description"))
        .and_then(Value::as_str)
        .and_then(flattened)
    {
        return Some(desc);
    }
    let detail = input.and_then(|v| {
        v.get("file_path")
            .or_else(|| v.get("notebook_path"))
            .and_then(Value::as_str)
            .and_then(workspace_basename)
            .or_else(|| v.get("command").and_then(Value::as_str))
            .or_else(|| v.get("pattern").and_then(Value::as_str))
            .or_else(|| v.get("query").and_then(Value::as_str))
            .or_else(|| v.get("url").and_then(Value::as_str))
    });
    match (flattened(name), detail.and_then(flattened)) {
        (Some(n), Some(d)) => Some(truncate_chars(&format!("{n}: {d}"), MAX_TEXT_CHARS)),
        (Some(n), None) => Some(n),
        (None, Some(d)) => Some(d),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, modified_s: i64, view_s: Option<i64>) -> AgySession {
        AgySession {
            id: id.into(),
            last_modified_ms: Some(modified_s * 1000),
            last_modified_s: modified_s,
            last_user_view_ms: view_s.map(|s| s * 1000),
            last_user_view_s: view_s,
            has_annotation: view_s.is_some(),
            ..AgySession::default()
        }
    }

    fn unread(platform: &str, id: &str, completed: i64) -> DesktopUnreadTask {
        DesktopUnreadTask {
            id: id.into(),
            platform: platform.into(),
            title: id.into(),
            workspace_path: None,
            workspace_label: None,
            completed_at_ms: completed,
            turn_duration_ms: None,
            last_user_prompt: None,
            last_reply_preview: None,
            parent_id: None,
        }
    }

    #[test]
    fn parses_antigravity_sqlite_dates_as_utc() {
        assert_eq!(parse_timestamp_ms("2026-11-06 15:00:00"), Some(1_793_977_200_000));
        assert_eq!(parse_timestamp_ms("2026-11-06 15:00:00.250"), Some(1_793_977_200_250));
        assert_eq!(parse_timestamp_ms("0001-01-01 00:00:00+00:00"), None);
    }

    #[test]
    fn idle_parent_waiting_on_delegation_runs_in_foreground_until_done() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-agy-delegation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("annotations")).unwrap();
        fs::create_dir_all(dir.join("conversations")).unwrap();
        fs::create_dir_all(dir.join("brain/root-1/.system_generated/subagents")).unwrap();
        fs::create_dir_all(dir.join("brain/side-1/.system_generated/subagents")).unwrap();
        fs::create_dir_all(dir.join("brain/sub-1/.system_generated/logs")).unwrap();
        let db_path = dir.join("conversation_summaries.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time TEXT NOT NULL,
                last_user_input_time TEXT NOT NULL,
                workspace_uris TEXT NOT NULL DEFAULT '[]',
                status TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                nesting_depth INTEGER NOT NULL DEFAULT 0,
                not_fully_idle INTEGER NOT NULL DEFAULT 0,
                killed INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE conversation_parents (
                conversation_id TEXT PRIMARY KEY,
                parent_id TEXT NOT NULL
            ) WITHOUT ROWID;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (
                'root-1', 'Mini Harness', 'reply', 10,
                '2026-11-12 12:29:20+00:00', '2026-11-12 12:04:37+00:00',
                '[\"file:///tmp/mini-harness\"]', 'CASCADE_RUN_STATUS_IDLE',
                '', '', 0, 1, 0
            )",
            [],
        )
        .unwrap();
        // Phase 1: Browser subagent running while parent turn is parked IDLE.
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (
                'sub-1', '', '', 20,
                '2026-11-12 12:31:00+00:00', '0001-01-01 00:00:00+00:00',
                '[\"file:///tmp/mini-harness\"]', 'CASCADE_RUN_STATUS_RUNNING',
                'browser', 'root-1', 1, 1, 0
            )",
            [],
        )
        .unwrap();
        fs::write(
            dir.join("brain/root-1/.system_generated/subagents/sub-1.json"),
            r#"{"conversationId":"sub-1","subagentDescriptor":{"typeName":"browser","role":"Ting Web Verifier"},"state":"SUBAGENT_STATE_ALIVE"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("brain/sub-1/.system_generated/logs/transcript.jsonl"),
            "{\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"tool_calls\":[{\"name\":\"update_focus\",\"args\":{\"focus\":\"\\\"Checking dark mode\\\"\"}}]}\n",
        )
        .unwrap();
        fs::write(
            dir.join("annotations/root-1.pbtxt"),
            "title:\"Mini Harness\" last_user_view_time:{seconds:1794485696 nanos:0}\n",
        )
        .unwrap();

        let now_ms = 1_794_486_700_000;
        let codex_dir = dir.join("empty-codex");
        let claude_dir = dir.join("empty-claude");
        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.set_claude_support_dirs(Vec::new());
        monitor.set_app_state("antigravity", true, Some(1_794_480_000_000));
        let snap = monitor.poll(&codex_dir, &dir, &claude_dir, now_ms);
        assert!(snap.unread.is_empty());
        assert!(snap.background.is_empty());
        assert_eq!(snap.running.len(), 1);
        assert_eq!(snap.running[0].id, "root-1");
        assert!(!snap.running[0].is_background);
        assert_eq!(
            snap.running[0].current_step.as_deref(),
            Some("Browser · Checking dark mode")
        );

        // Phase 2: Browser subagent finishes (kept SUBAGENT_STATE_ALIVE on disk, IDLE in DB),
        // while a research subagent spawned inside a side question (`conversation_parents`) runs.
        conn.execute(
            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0 WHERE conversation_id = 'sub-1'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_parents VALUES ('side-1', 'root-1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (
                'sub-2', '', '', 8,
                '2026-11-12 12:31:10+00:00', '0001-01-01 00:00:00+00:00',
                '[\"file:///tmp/mini-harness\"]', 'CASCADE_RUN_STATUS_RUNNING',
                'research', 'side-1', 2, 1, 0
            )",
            [],
        )
        .unwrap();
        fs::write(
            dir.join("brain/side-1/.system_generated/subagents/sub-2.json"),
            r#"{"conversationId":"sub-2","subagentDescriptor":{"typeName":"research","role":"Repo Explorer"},"state":"SUBAGENT_STATE_ALIVE"}"#,
        )
        .unwrap();
        let snap_side = monitor.poll(&codex_dir, &dir, &claude_dir, now_ms + 5_000);
        assert!(snap_side.unread.is_empty());
        assert!(snap_side.background.is_empty());
        assert_eq!(snap_side.running.len(), 1);
        assert_eq!(
            snap_side.running[0].current_step.as_deref(),
            Some("Subagent · Repo Explorer")
        );

        // Phase 3: Swarm active worker + handoff debounce (`last_nudged_seq > last_read_seq`),
        // excluding `killed`, `coordinator`, and `monitor` from worker counts.
        conn.execute(
            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0 WHERE conversation_id = 'sub-2'",
            [],
        )
        .unwrap();
        for (cid, name, status, nfi, killed) in [
            ("w-a", "worker-a", "CASCADE_RUN_STATUS_RUNNING", 1, 0),
            ("w-b", "worker-b", "CASCADE_RUN_STATUS_IDLE", 0, 0),
            ("w-c", "worker-c", "CASCADE_RUN_STATUS_IDLE", 0, 0),
            ("w-dead", "old-scout", "CASCADE_RUN_STATUS_IDLE", 0, 1),
            ("mon-1", "monitor", "CASCADE_RUN_STATUS_RUNNING", 1, 0),
        ] {
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (
                    ?1, '', '', 5,
                    '2026-11-12 12:31:20+00:00', '0001-01-01 00:00:00+00:00',
                    '[\"file:///tmp/mini-harness\"]', ?2,
                    ?3, 'root-1', 1, ?4, ?5
                )",
                rusqlite::params![cid, status, name, nfi, killed],
            )
            .unwrap();
        }
        fs::create_dir_all(dir.join("brain/root-1/.system_generated/swarm")).unwrap();
        fs::write(
            dir.join("brain/root-1/.system_generated/swarm/members.json"),
            serde_json::json!({
                "title": "Test Swarm",
                "members": {
                    "coordinator": {"conversation_id": "root-1", "role": "coordinator", "last_read_seq": 4, "last_nudged_seq": 4, "killed": false},
                    "monitor": {"conversation_id": "mon-1", "role": "worker", "last_read_seq": 4, "last_nudged_seq": 4, "killed": false},
                    "old-scout": {"conversation_id": "w-dead", "role": "worker", "last_read_seq": 2, "last_nudged_seq": 2, "killed": true},
                    "worker-a": {"conversation_id": "w-a", "role": "worker", "last_read_seq": 4, "last_nudged_seq": 4, "killed": false},
                    "worker-b": {"conversation_id": "w-b", "role": "worker", "last_read_seq": 4, "last_nudged_seq": 5, "killed": false},
                    "worker-c": {"conversation_id": "w-c", "role": "worker", "last_read_seq": 4, "last_nudged_seq": 4, "killed": false}
                }
            })
            .to_string(),
        )
        .unwrap();
        let snap_swarm = monitor.poll(&codex_dir, &dir, &claude_dir, now_ms + 10_000);
        assert!(snap_swarm.unread.is_empty());
        assert!(snap_swarm.background.is_empty());
        assert_eq!(snap_swarm.running.len(), 1);
        assert_eq!(
            snap_swarm.running[0].current_step.as_deref(),
            Some("Swarm (2/3) · worker-a, worker-b")
        );

        // Phase 4: All workers finish while `monitor` still wakes up on its cron (`steps.status = 2`).
        // Root now becomes Unread once, and `monitor` does NOT keep root Running or Background.
        conn.execute(
            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0 WHERE conversation_id = 'w-a'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE conversation_summaries SET last_modified_time = '2026-11-12 12:31:40+00:00', not_fully_idle = 1 WHERE conversation_id = 'root-1'",
            [],
        )
        .unwrap();
        let mon_db = Connection::open(dir.join("conversations/mon-1.db")).unwrap();
        mon_db
            .execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER NOT NULL); INSERT INTO steps VALUES (6, 2);")
            .unwrap();
        drop(mon_db);
        fs::write(
            dir.join("brain/root-1/.system_generated/swarm/members.json"),
            serde_json::json!({
                "title": "Test Swarm",
                "members": {
                    "coordinator": {"conversation_id": "root-1", "role": "coordinator", "last_read_seq": 6, "last_nudged_seq": 6, "killed": false},
                    "monitor": {"conversation_id": "mon-1", "role": "worker", "last_read_seq": 6, "last_nudged_seq": 6, "killed": false},
                    "old-scout": {"conversation_id": "w-dead", "role": "worker", "last_read_seq": 2, "last_nudged_seq": 2, "killed": true},
                    "worker-a": {"conversation_id": "w-a", "role": "worker", "last_read_seq": 6, "last_nudged_seq": 6, "killed": false},
                    "worker-b": {"conversation_id": "w-b", "role": "worker", "last_read_seq": 6, "last_nudged_seq": 6, "killed": false},
                    "worker-c": {"conversation_id": "w-c", "role": "worker", "last_read_seq": 6, "last_nudged_seq": 6, "killed": false}
                }
            })
            .to_string(),
        )
        .unwrap();
        let snap_done = monitor.poll(&codex_dir, &dir, &claude_dir, now_ms + 25_000);
        assert!(snap_done.running.is_empty());
        assert!(snap_done.background.is_empty());
        assert_eq!(snap_done.unread.len(), 1);
        assert_eq!(snap_done.unread[0].id, "root-1");

        monitor.mark_opened("antigravity", "root-1", now_ms + 26_000);
        let snap_opened = monitor.poll(&codex_dir, &dir, &claude_dir, now_ms + 27_000);
        assert!(snap_opened.unread.is_empty());
        assert!(snap_opened.running.is_empty());
        assert!(snap_opened.background.is_empty());

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_pbtxt_view_time() {
        let parsed = parse_pbtxt_annotation(
            "title: \"\\344\\277\\256\\345\\244\\215\"\nlast_user_view_time {\n  seconds: 1700000010\n  nanos: 500000000\n}\nmarked_as_unread: true\n",
        );
        assert_eq!(parsed.title.as_deref(), Some("修复"));
        assert_eq!(parsed.last_user_view_ms, Some(1_700_000_010_500));
        assert!(parsed.marked_as_unread);
    }

    #[test]
    fn codex_identity_matches_codex_desktop_key() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let json: Value = serde_json::json!({
            "electron-thread-read-state-v1": {"unreadByIdentity": {
                "me": {"local:h": ["t1"], "remote-control:x": ["r1"]},
                "other": {"local:h": ["t2"]}
            }}
        });
        let mine = codex_unread_ids(&json, Some("me"));
        assert!(mine.contains("t1") && !mine.contains("t2") && !mine.contains("r1"));

        let conn = Connection::open_in_memory().unwrap();
        assert!(codex_db_unread_ids(&conn).is_none());
        conn.execute_batch(
            "CREATE TABLE thread_read_receipts (thread_id TEXT PRIMARY KEY, first_unread_turn TEXT);
             INSERT INTO thread_read_receipts VALUES ('u1', 'turn-1'), ('r1', NULL), ('r2', '');",
        )
        .unwrap();
        let db_unread = codex_db_unread_ids(&conn).unwrap();
        assert_eq!(db_unread, HashSet::from(["u1".to_string()]));
    }

    #[test]
    fn follows_codex_turn_across_appends() {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("tokenbar-codex-turn-{}.jsonl", std::process::id()));
        let started = r#"{"timestamp":"2026-11-06T16:00:00.000Z","type":"event_msg","payload":{"type":"task_started"}}"#;
        let note = r#"{"timestamp":"2026-11-06T16:00:05.000Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","phase":"commentary","content":[{"type":"Text","text":"正在检查构建"}]}}}"#;
        fs::write(&path, format!("{started}\n{note}\n")).unwrap();
        let mut monitor = DesktopTaskMonitor::new(None);
        let state = monitor.codex_turn_state(&path, fs::metadata(&path).unwrap().len());
        assert!(state.running);
        assert_eq!(state.activity.as_deref(), Some("正在检查构建"));
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, r#"{{"timestamp":"2026-11-06T16:01:00.000Z","type":"event_msg","payload":{{"type":"task_complete"}}}}"#).unwrap();
        drop(file);
        assert!(!monitor.codex_turn_state(&path, fs::metadata(&path).unwrap().len()).running);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn antigravity_turn_unread_until_viewed() {
        let mut tracker = AgyTracker::restore(None);
        let none = HashSet::new();
        let mut sessions = HashMap::from([("a".to_string(), session("a", 1_000, Some(1_010)))]);
        assert!(tracker.update(&sessions, &none, &none, false, 1_020_000).is_empty());
        sessions.insert("a".into(), session("a", 1_100, Some(1_010)));
        assert!(tracker.update(&sessions, &none, &none, false, 1_110_000).contains("a"));
        tracker.mark_viewed("a", 1_120_000, 1_120_000, true);
        assert!(tracker.update(&sessions, &none, &none, false, 1_121_000).is_empty());
    }

    #[test]
    fn antigravity_turn_watched_in_front_is_read() {
        let mut tracker = AgyTracker::restore(None);
        let none = HashSet::new();
        let working = HashSet::from(["a".to_string()]);
        let mut sessions = HashMap::from([("a".to_string(), session("a", 1_000, Some(1_010)))]);
        tracker.update(&sessions, &working, &none, true, 1_020_000);
        sessions.insert("a".into(), session("a", 1_100, Some(1_010)));
        assert!(tracker.update(&sessions, &none, &none, true, 1_110_000).is_empty());
    }

    #[test]
    fn notify_user_ends_turn_without_waiting() {
        let notify = serde_json::json!([{"name": "notify_user", "args": {"Message": "\"做完了\""}}]);
        assert!(!antigravity_pauses_for_user(notify.as_array().unwrap()));
        let review = serde_json::json!([{"name": "write_file", "args": {"ArtifactMetadata": "{\"RequestFeedback\": true}"}}]);
        assert!(antigravity_pauses_for_user(review.as_array().unwrap()));
    }

    #[test]
    fn brief_codex_visit_keeps_task_unread_until_dwell() {
        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.accept("codex", vec![unread("codex", "t", 1_000)], None, 2_000);
        // Codex clears its unread mark after a one-second pass through the app.
        monitor.record_foreground(Some("codex"), 3_000);
        monitor.record_foreground(None, 4_000);
        monitor.accept("codex", vec![], None, 4_500);
        assert_eq!(monitor.publish("codex", 4_500).len(), 1);
        // A later visit of three seconds reads it.
        monitor.record_foreground(Some("codex"), 10_000);
        monitor.accept("codex", vec![], None, 13_500);
        assert!(monitor.publish("codex", 13_500).is_empty());
    }

    #[test]
    fn opened_task_hidden_until_newer_turn() {
        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.accept("codex", vec![unread("codex", "t", 1_000)], None, 2_000);
        monitor.mark_opened("codex", "t", 5_000);
        assert!(monitor.publish("codex", 6_000).is_empty());
        monitor.accept("codex", vec![unread("codex", "t", 9_000)], None, 9_500);
        assert_eq!(monitor.publish("codex", 9_500).len(), 1);
    }

    #[test]
    fn root_running_steps_classify_daemon_command_timer_and_cron_as_background() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-agy-bg-steps-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("annotations")).unwrap();
        fs::create_dir_all(dir.join("conversations")).unwrap();
        fs::create_dir_all(dir.join("brain/root-bg/.system_generated/logs")).unwrap();

        let summary_conn = Connection::open(dir.join("conversation_summaries.db")).unwrap();
        summary_conn
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    step_count INTEGER NOT NULL DEFAULT 0,
                    last_modified_time TEXT NOT NULL,
                    last_user_input_time TEXT NOT NULL,
                    workspace_uris TEXT NOT NULL DEFAULT '[]',
                    status TEXT NOT NULL DEFAULT '',
                    agent_name TEXT NOT NULL DEFAULT '',
                    parent_conversation_id TEXT NOT NULL DEFAULT '',
                    nesting_depth INTEGER NOT NULL DEFAULT 0,
                    not_fully_idle INTEGER NOT NULL DEFAULT 0,
                    killed INTEGER NOT NULL DEFAULT 0
                );",
            )
            .unwrap();
        // `not_fully_idle = 0` mirrors Antigravity's real state when only `IsDaemon: true` runs.
        summary_conn
            .execute(
                "INSERT INTO conversation_summaries VALUES (
                    'root-bg', 'Preview Server', 'started', 20,
                    '2026-11-12 12:30:00+00:00', '2026-11-12 12:29:00+00:00',
                    '[\"file:///tmp/web\"]', 'CASCADE_RUN_STATUS_IDLE',
                    '', '', 0, 0, 0
                )",
                [],
            )
            .unwrap();
        drop(summary_conn);

        // Viewed before `last_modified_time` (`1794486600`): while background steps run,
        // the session stays in `background` and does NOT enter `unread` ("done") until truly idle.
        fs::write(
            dir.join("annotations/root-bg.pbtxt"),
            "title:\"Preview Server\" last_user_view_time:{seconds:1794486500 nanos:0}\n",
        )
        .unwrap();

        let lines = [
            serde_json::json!({
                "step_index": 10,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "created_at": "2026-11-12T12:29:50Z",
                "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": "\"npm run dev\"", "IsDaemon": "true", "toolSummary": "\"Dev server startup\""}},
                    {"name": "run_command", "args": {"CommandLine": "\"cargo build\"", "toolSummary": "\"Build preview\""}},
                    {"name": "schedule", "args": {"DurationSeconds": "180", "Prompt": "\"Check preview\""}},
                    {"name": "schedule", "args": {"CronExpression": "\"*/5 * * * *\"", "Prompt": "\"Sync status\""}}
                ]
            }),
            serde_json::json!({
                "step_index": 11,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "created_at": "2026-11-12T12:29:51Z",
                "content": "Tool is running as a background task with task id: root-bg/task-11\nTask Description: npm run dev"
            }),
            serde_json::json!({
                "step_index": 12,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "created_at": "2026-11-12T12:29:52Z",
                "content": "Tool is running as a background task with task id: root-bg/task-12\nTask Description: cargo build"
            }),
            serde_json::json!({
                "step_index": 13,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "created_at": "2026-11-12T12:29:53Z",
                "content": "Tool is running as a background task with task id: root-bg/task-13\nTask Description: Timer: 3m, Prompt: Check preview"
            }),
            serde_json::json!({
                "step_index": 14,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "created_at": "2026-11-12T12:29:54Z",
                "content": "Tool is running as a background task with task id: root-bg/task-14\nTask Description: Cron: */5 * * * *, Prompt: Sync status"
            }),
            // NotificationTimeoutSeconds emits `sender=root-bg/task-12` while task-12 is still running.
            serde_json::json!({
                "step_index": 15,
                "type": "SYSTEM_MESSAGE",
                "created_at": "2026-11-12T12:31:52Z",
                "content": "[Message] sender=root-bg/task-12 content=Background command is still running after 120s"
            }),
        ];
        let transcript_text: String = lines.iter().map(|v| format!("{v}\n")).collect();
        fs::write(
            dir.join("brain/root-bg/.system_generated/logs/transcript.jsonl"),
            transcript_text,
        )
        .unwrap();

        let conv_db = Connection::open(dir.join("conversations/root-bg.db")).unwrap();
        conv_db
            .execute_batch(
                "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER NOT NULL, metadata BLOB);
                 INSERT INTO steps (idx, status) VALUES (11, 2), (12, 2), (13, 2), (14, 2);",
            )
            .unwrap();

        let now_ms = 1_794_486_750_000;
        let codex_dir = dir.join("empty-codex");
        let claude_dir = dir.join("empty-claude");
        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.set_claude_support_dirs(Vec::new());
        monitor.set_app_state("antigravity", true, Some(1_794_480_000_000));

        // At ~2m 38s (< 5 min): non-daemon steps (12, 13, 14) still block `unread` ("done"),
        // keeping the session in `background`.
        let snap = monitor.poll(&codex_dir, &dir, &claude_dir, now_ms);
        assert!(snap.running.is_empty());
        assert!(snap.unread.is_empty());
        assert_eq!(snap.background.len(), 1);
        assert!(snap.background[0].is_background);
        assert_eq!(
            snap.background[0].current_step.as_deref(),
            Some("Daemon · Dev server startup · Build preview · Timer · Check preview · Cron · Sync status")
        );

        // Once ordinary background steps run for >= 5 minutes (latest started at `12:29:54Z` = `1_794_486_594_000`),
        // they stop blocking completion and let the session enter `unread` ("done") without duplicating in `background`.
        let snap_timeout = monitor.poll(&codex_dir, &dir, &claude_dir, 1_794_486_594_000 + AGY_BG_COMPLETION_HOLD_MS);
        assert_eq!(
            snap_timeout.unread.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["root-bg"]
        );
        assert!(snap_timeout.background.is_empty());

        // Non-daemon tasks finish (`status = 3`), leaving only the `IsDaemon: true` step (`idx = 11`).
        // Opening/reading the completed turn clears `unread`, while the live daemon remains visible in
        // `background` even past the 6h `last_modified_time` window.
        conv_db
            .execute("UPDATE steps SET status = 3 WHERE idx IN (12, 13, 14)", [])
            .unwrap();
        let late_ms = now_ms + 7 * 60 * 60 * 1000;
        monitor.mark_opened("antigravity", "root-bg", late_ms);
        let snap_daemon = monitor.poll(&codex_dir, &dir, &claude_dir, late_ms + 1_000);
        assert!(snap_daemon.unread.is_empty());
        assert_eq!(snap_daemon.background.len(), 1);
        assert_eq!(
            snap_daemon.background[0].current_step.as_deref(),
            Some("Daemon · Dev server startup")
        );

        // If a new turn runs and finishes with ONLY `IsDaemon: true` or a previous-turn step (`idx < last_user_input_step_index`)
        // active in the background, it enters `unread` ("done") immediately (0s, without waiting 5 minutes).
        conv_db
            .execute("INSERT INTO steps (idx, status) VALUES (18, 2)", [])
            .unwrap();
        let mut extra_lines = String::new();
        extra_lines.push_str(&format!(
            "{}\n{}\n{}\n",
            serde_json::json!({
                "step_index": 17,
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "created_at": "2026-11-12T19:40:00Z",
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "\"python3 watch.py\"", "toolSummary": "\"Slot watcher\""}}]
            }),
            serde_json::json!({
                "step_index": 18,
                "type": "GENERIC",
                "source": "MODEL",
                "status": "RUNNING",
                "created_at": "2026-11-12T19:40:01Z",
                "content": "Tool is running as a background task with task id: root-bg/task-18\nTask Description: python3 watch.py"
            }),
            serde_json::json!({
                "step_index": 20,
                "type": "USER_INPUT",
                "source": "USER_EXPLICIT",
                "created_at": "2026-11-12T19:41:00Z",
                "content": "<USER_REQUEST>改一下看板位置</USER_REQUEST>"
            }),
        ));
        let mut tf = fs::OpenOptions::new()
            .append(true)
            .open(dir.join("brain/root-bg/.system_generated/logs/transcript.jsonl"))
            .unwrap();
        std::io::Write::write_all(&mut tf, extra_lines.as_bytes()).unwrap();
        drop(tf);
        let summary_conn = Connection::open(dir.join("conversation_summaries.db")).unwrap();
        summary_conn
            .execute(
                "UPDATE conversation_summaries SET last_modified_time = '2026-11-12 19:41:30+00:00', last_user_input_time = '2026-11-12 19:41:00+00:00'",
                [],
            )
            .unwrap();
        drop(summary_conn);
        // Only 90s after step 18 started (< 5 min), but step 18 < step 20 (`USER_EXPLICIT`), so Turn 20 enters `unread` immediately!
        let snap_prev_turn = monitor.poll(&codex_dir, &dir, &claude_dir, 1_794_512_491_000);
        assert_eq!(
            snap_prev_turn.unread.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["root-bg"]
        );

        // Final background steps finish (`status = 3`) -> once opened/read, `background` is also empty.
        conv_db
            .execute("UPDATE steps SET status = 3 WHERE idx IN (11, 18)", [])
            .unwrap();
        monitor.mark_opened("antigravity", "root-bg", 1_794_512_500_000);
        let snap_cleared = monitor.poll(&codex_dir, &dir, &claude_dir, 1_794_512_501_000);
        assert!(snap_cleared.background.is_empty());
        assert!(snap_cleared.unread.is_empty());

        drop(conv_db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clearing_unread_in_agent_releases_held_task_immediately() {
        let mut monitor = DesktopTaskMonitor::new(None);
        let none = HashSet::new();
        let existing = Some(HashSet::from(["a".to_string(), "b".to_string()]));
        let mut sessions = HashMap::from([
            ("a".to_string(), session("a", 1_000, Some(1_010))),
            ("b".to_string(), session("b", 1_000, Some(1_005))),
        ]);
        assert!(monitor.agy.update(&sessions, &none, &none, false, 1_020_000).is_empty());

        // Turn finishes on `a` (which was already `shown_session_id`) while in background.
        sessions.insert("a".into(), session("a", 1_100, Some(1_010)));
        let unread_ids = monitor.agy.update(&sessions, &none, &none, false, 1_110_000);
        assert!(unread_ids.contains("a"));
        monitor.accept("antigravity", vec![unread("antigravity", "a", 1_100_000)], existing.clone(), 1_110_000);
        assert_eq!(monitor.publish("antigravity", 1_110_000).len(), 1);

        // User clears unread on `a` inside Antigravity (even while `b` also updates in the same poll).
        sessions.insert("a".into(), session("a", 1_100, Some(1_120)));
        sessions.insert("b".into(), session("b", 1_000, Some(1_120)));
        let unread_ids = monitor.agy.update(&sessions, &none, &none, true, 1_121_000);
        assert!(unread_ids.is_empty());
        monitor.accept("antigravity", vec![], existing, 1_121_000);
        assert!(monitor.publish("antigravity", 1_121_000).is_empty());

        // Codex activity timestamp in `.codex-global-state.json` also releases held task immediately.
        monitor.accept("codex", vec![unread("codex", "t1", 2_000)], None, 2_100);
        let state_json = serde_json::json!({
            "electron-persisted-atom-state": {
                "thread-user-activity-times-v1": {
                    "[\"local\",\"t1\"]": 2_500
                }
            }
        });
        monitor.codex_activity_ms = codex_activity_times(&state_json);
        monitor.accept("codex", vec![], None, 2_600);
        assert!(monitor.publish("codex", 2_600).is_empty());
    }

    #[test]
    fn antigravity_turn_prefers_steps_and_focus_over_tool_calls() {
        let mut turn = AgyTurn::default();
        turn.apply(r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","content":"<USER_REQUEST>\n开一台新机器\n</USER_REQUEST>"}"#);
        turn.apply(r#"{"type":"PLANNER_RESPONSE","source":"MODEL","tool_calls":[{"name":"run_command","args":{"toolSummary":"\"Query GCP instances\""}}]}"#);
        assert_eq!(turn.activity().as_deref(), Some("Query GCP instances"));

        turn.apply(r#"{"step_index":10,"type":"PLANNER_RESPONSE","source":"MODEL","content":"请选择区域","tool_calls":[{"name":"update_focus","args":{"focus":"\"等待选择部署区域\""}},{"name":"ask_question","args":{"questions":"[{\"question\":\"新机器开在哪个区域？\"}]"}}]}"#);
        assert!(turn.waiting);
        assert_eq!(turn.activity(), None);

        // `update_focus` finishes immediately, while `ask_question` (step 12) still waits.
        turn.apply(r#"{"step_index":11,"type":"GENERIC","source":"MODEL","status":"DONE","content":"OK"}"#);
        assert!(turn.waiting);

        // User answers `ask_question` (step 12).
        turn.apply(r#"{"step_index":12,"type":"GENERIC","source":"MODEL","status":"DONE","content":"A1: 美西俄勒冈"}"#);
        assert!(!turn.waiting);

        turn.apply(r#"{"type":"PLANNER_RESPONSE","source":"MODEL","tool_calls":[{"name":"update_focus","args":{"focus":"\"分配俄勒冈 Premium IP\""}},{"name":"update_steps","args":{"steps":"[{\"status\":\"done\",\"title\":\"核对俄勒冈子网与 SSH 密钥配置\"},{\"status\":\"in_progress\",\"title\":\"分配 Premium IP 并创建俄勒冈实例\"},{\"status\":\"pending\",\"title\":\"验证 SSH 与 IP 路由并同步 1Password\"}]"}},{"name":"run_command","args":{"toolSummary":"\"Reserve IP\""}}]}"#);
        assert_eq!(turn.activity().as_deref(), Some("2/3 分配 Premium IP 并创建俄勒冈实例"));

        // Low-level tool calls inside the active step keep the checklist step.
        turn.apply(r#"{"type":"PLANNER_RESPONSE","source":"MODEL","tool_calls":[{"name":"read_file","args":{"Path":"\"/tmp/task.log\""}}]}"#);
        assert_eq!(turn.activity().as_deref(), Some("2/3 分配 Premium IP 并创建俄勒冈实例"));

        // Once all steps finish, activity falls back to the latest focus or progress note.
        turn.apply(r#"{"type":"PLANNER_RESPONSE","source":"MODEL","tool_calls":[{"name":"update_steps","args":{"steps":"[{\"status\":\"done\",\"title\":\"核对俄勒冈子网与 SSH 密钥配置\"},{\"status\":\"done\",\"title\":\"分配 Premium IP 并创建俄勒冈实例\"},{\"status\":\"done\",\"title\":\"验证 SSH 与 IP 路由并同步 1Password\"}]"}}]}"#);
        assert_eq!(turn.activity().as_deref(), Some("分配俄勒冈 Premium IP"));
    }

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    fn build_leveldb_block(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut block = Vec::new();
        for (k, v) in entries {
            encode_varint(0, &mut block);
            encode_varint(k.len() as u64, &mut block);
            encode_varint(v.len() as u64, &mut block);
            block.extend_from_slice(k);
            block.extend_from_slice(v);
        }
        block.extend_from_slice(&0u32.to_le_bytes()); // 1 restart at 0 -> wait: num_restarts = 1
        block.extend_from_slice(&1u32.to_le_bytes());
        block
    }

    fn build_leveldb_table(entries: &[(&[u8], &[u8])], snappy_compress_block: bool) -> Vec<u8> {
        let data_block = build_leveldb_block(entries);
        let (payload, compression_type) = if snappy_compress_block {
            // Snappy literal encoding supporting up to 65536 bytes.
            let mut s = Vec::new();
            encode_varint(data_block.len() as u64, &mut s);
            let len_m1 = data_block.len() - 1;
            if len_m1 < 60 {
                s.push((len_m1 as u8) << 2);
            } else if len_m1 <= 0xFF {
                s.push(60u8 << 2);
                s.push(len_m1 as u8);
            } else {
                s.push(61u8 << 2);
                s.extend_from_slice(&(len_m1 as u16).to_le_bytes());
            }
            s.extend_from_slice(&data_block);
            (s, 1u8)
        } else {
            (data_block, 0u8)
        };
        let data_size = payload.len();
        let mut file = payload;
        file.push(compression_type);
        file.extend_from_slice(&[0u8; 4]); // crc

        let mut handle = Vec::new();
        encode_varint(0, &mut handle);
        encode_varint(data_size as u64, &mut handle);
        let last_key = entries.last().unwrap().0;
        let idx_block = build_leveldb_block(&[(last_key, &handle)]);
        let idx_offset = file.len();
        let idx_size = idx_block.len();
        file.extend_from_slice(&idx_block);
        file.push(0u8);
        file.extend_from_slice(&[0u8; 4]);

        let mut footer = Vec::new();
        encode_varint(0, &mut footer);
        encode_varint(0, &mut footer);
        encode_varint(idx_offset as u64, &mut footer);
        encode_varint(idx_size as u64, &mut footer);
        footer.resize(40, 0);
        footer.extend_from_slice(&LEVELDB_TABLE_MAGIC.to_le_bytes());
        file.extend_from_slice(&footer);
        file
    }

    fn build_leveldb_log(seq: u64, entries: &[(u8, &[u8], &[u8])]) -> Vec<u8> {
        let mut batch = Vec::new();
        batch.extend_from_slice(&seq.to_le_bytes());
        batch.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for (kind, k, v) in entries {
            batch.push(*kind);
            encode_varint(k.len() as u64, &mut batch);
            batch.extend_from_slice(k);
            if *kind == 1 {
                encode_varint(v.len() as u64, &mut batch);
                batch.extend_from_slice(v);
            }
        }
        let mut rec = Vec::new();
        rec.extend_from_slice(&[0u8; 4]); // crc
        rec.extend_from_slice(&(batch.len() as u16).to_le_bytes());
        rec.push(1u8); // FULL record
        rec.extend_from_slice(&batch);
        rec
    }

    #[test]
    fn claude_leveldb_reads_snappy_table_and_wal_override() {
        let dir = std::env::temp_dir().join(format!("tokenbar-claude-ldb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut internal_key = CLAUDE_UNREAD_KEY.to_vec();
        let tag_seq5: u64 = (5 << 8) | 1;
        internal_key.extend_from_slice(&tag_seq5.to_le_bytes());
        let table = build_leveldb_table(
            &[(&internal_key, b"\x01{\"state\":{\"unreadIds\":[\"local_old\"]}}")],
            true,
        );
        let ldb_path = dir.join("000001.ldb");
        fs::write(&ldb_path, table).unwrap();

        let mut files = BTreeMap::new();
        files.insert(ldb_path.clone(), file_stamp(&ldb_path).unwrap());
        assert_eq!(read_claude_leveldb_unread(&files), HashSet::from(["local_old".to_string()]));

        // WAL log with higher seq overrides SSTable value (including UTF-16LE encoding).
        let json = "{\"state\":{\"unreadIds\":[\"local_new\"],\"explicitUnreadIds\":[\"local_exp\"]}}";
        let mut utf16 = vec![0x00u8];
        for unit in json.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let log_path = dir.join("000002.log");
        fs::write(&log_path, build_leveldb_log(10, &[(1, CLAUDE_UNREAD_KEY, &utf16)])).unwrap();
        files.insert(log_path.clone(), file_stamp(&log_path).unwrap());
        assert_eq!(
            read_claude_leveldb_unread(&files),
            HashSet::from(["local_new".to_string(), "local_exp".to_string()])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_main_log_parses_focus_changes() {
        let path = std::env::temp_dir().join(format!("tokenbar-claude-log-{}.log", std::process::id()));
        fs::write(
            &path,
            "2026-11-14 10:00:00 [info] [CCD] LocalSessions.setFocusedSession: sessionId=local_a\n\
             2026-11-14 10:00:05 [info] [CCD] LocalSessions.setFocusedSession: sessionId=null\n\
             2026-11-14 10:00:10 [info] [CCD] LocalSessions.setFocusedSession: sessionId=local_b\n",
        )
        .unwrap();
        let (shown, changes) = read_claude_main_log(&path, fs::metadata(&path).unwrap().len());
        assert_eq!(shown, ClaudeShownSession::Session("local_b".into()));
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0].session_id.as_deref(), Some("local_a"));
        assert_eq!(changes[1].session_id, None);
        assert_eq!(changes[2].session_id.as_deref(), Some("local_b"));
        assert!(changes[2].at_ms > changes[0].at_ms);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn claude_tracker_turn_and_focus_unread_lifecycle() {
        let mut tracker = ClaudeTracker::restore(None);
        let empty = HashSet::new();
        let mut sessions = HashMap::from([(
            "local_a".to_string(),
            ClaudeSession {
                id: "local_a".into(),
                completed_turns: 1,
                last_focused_at: 100,
                modified_ms: 100,
                ..ClaudeSession::default()
            },
        )]);
        // Baseline establishes initial state without firing.
        assert!(tracker
            .update(&empty, 0, &sessions, &empty, &empty, false, || ClaudeShownSession::Session("local_a".into()), 200)
            .is_empty());

        // Turn completes while Claude is in background -> unread even though LevelDB hasn't committed yet.
        sessions.get_mut("local_a").unwrap().completed_turns = 2;
        sessions.get_mut("local_a").unwrap().modified_ms = 500;
        let unread = tracker.update(
            &empty,
            400,
            &sessions,
            &empty,
            &empty,
            false,
            || ClaudeShownSession::Session("local_a".into()),
            600,
        );
        assert_eq!(unread, HashSet::from(["local_a".to_string()]));

        // Bringing Claude to foreground while `local_a` is shown clears `until_seen` unread.
        let unread_after_seen = tracker.update(
            &empty,
            400,
            &sessions,
            &empty,
            &empty,
            true,
            || ClaudeShownSession::Session("local_a".into()),
            700,
        );
        assert!(unread_after_seen.is_empty());
    }

    #[test]
    fn claude_collect_poll_covers_running_starting_waiting_background_and_unread() {
        let base = std::env::temp_dir().join(format!("tokenbar-claude-poll-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let support = base.join("support");
        let sessions_dir = support.join("claude-code-sessions/org/env");
        let ldb_dir = support.join("Local Storage/leveldb");
        let logs_dir = support.join("logs");
        let claude_root = base.join("claude_root");
        let workspace = if cfg!(windows) { r"C:\repo\demo" } else { "/repo/demo" };
        let project_dir = claude_root.join("projects").join(encode_claude_project_dir(workspace));
        let codex_root = base.join("codex");
        let agy_root = base.join("agy");
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::create_dir_all(&ldb_dir).unwrap();
        fs::create_dir_all(&logs_dir).unwrap();
        fs::create_dir_all(&project_dir).unwrap();

        let now_ms = 1_794_600_000_000i64;
        // 1. Running session with update_plan step + background monitor already finished
        fs::write(
            sessions_dir.join("local_run.json"),
            serde_json::json!({
                "sessionId": "local_run",
                "cliSessionId": "cli-run",
                "cwd": workspace,
                "title": "Running session",
                "lastActivityAt": now_ms - 5_000,
                "isArchived": false
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            project_dir.join("cli-run.jsonl"),
            format!(
                "{}\n{}\n",
                serde_json::json!({
                    "type": "user",
                    "timestamp": now_ms - 10_000,
                    "message": {"content": "Fix the build"}
                }),
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": now_ms - 5_000,
                    "message": {
                        "stop_reason": "tool_use",
                        "content": [{
                            "type": "tool_use",
                            "id": "t1",
                            "name": "mcp__ccd_turn__update_plan",
                            "input": {"items": [{"content": "Run cargo test", "status": "in_progress"}]}
                        }]
                    }
                })
            ),
        )
        .unwrap();

        // 2. Starting session (`pendingFirstStart`)
        fs::write(
            sessions_dir.join("local_start.json"),
            serde_json::json!({
                "sessionId": "local_start",
                "cwd": workspace,
                "title": "Starting session",
                "pendingFirstStart": true,
                "lastActivityAt": now_ms - 2_000,
                "isArchived": false
            })
            .to_string(),
        )
        .unwrap();

        // 3. Waiting session (`AskUserQuestion`)
        fs::write(
            sessions_dir.join("local_wait.json"),
            serde_json::json!({
                "sessionId": "local_wait",
                "cliSessionId": "cli-wait",
                "cwd": workspace,
                "title": "Waiting session",
                "lastActivityAt": now_ms - 3_000,
                "isArchived": false
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            project_dir.join("cli-wait.jsonl"),
            serde_json::json!({
                "type": "assistant",
                "timestamp": now_ms - 3_000,
                "message": {
                    "stop_reason": "tool_use",
                    "content": [{"type": "tool_use", "id": "t2", "name": "AskUserQuestion", "input": {}}]
                }
            })
            .to_string()
                + "\n",
        )
        .unwrap();

        // 4. Unread session with background task + preview
        fs::write(
            sessions_dir.join("local_unread.json"),
            serde_json::json!({
                "sessionId": "local_unread",
                "cliSessionId": "cli-unread",
                "cwd": workspace,
                "title": "Unread session",
                "lastActivityAt": now_ms - 4_000,
                "isArchived": false
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            project_dir.join("cli-unread.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                serde_json::json!({
                    "type": "user",
                    "timestamp": now_ms - 20_000,
                    "message": {"content": "Watch the deploy"}
                }),
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": now_ms - 15_000,
                    "message": {
                        "stop_reason": "tool_use",
                        "content": [{
                            "type": "tool_use",
                            "id": "bg1",
                            "name": "Bash",
                            "input": {"description": "Watch deploy logs", "run_in_background": true}
                        }]
                    }
                }),
                serde_json::json!({
                    "type": "user",
                    "timestamp": now_ms - 14_000,
                    "message": {"content": [{"type": "tool_result", "tool_use_id": "bg1", "content": "started"}]},
                    "toolUseResult": {"backgroundTaskId": "bg-task-1"}
                })
            ) + &format!(
                "{}\n",
                serde_json::json!({
                    "type": "assistant",
                    "timestamp": now_ms - 4_000,
                    "message": {
                        "stop_reason": "end_turn",
                        "content": [{"type": "text", "text": "**Deploy watcher armed.**"}]
                    }
                })
            ),
        )
        .unwrap();

        fs::write(
            ldb_dir.join("000001.log"),
            build_leveldb_log(1, &[(1, CLAUDE_UNREAD_KEY, b"\x01{\"state\":{\"unreadIds\":[\"local_unread\"]}}")]),
        )
        .unwrap();

        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.set_claude_support_dirs(vec![support.clone()]);
        monitor.set_app_state("claude", true, Some(now_ms - 60_000));
        let snap = monitor.poll(&codex_root, &agy_root, &claude_root, now_ms);

        let running_ids: HashMap<String, Option<String>> = snap
            .running
            .iter()
            .filter(|t| t.platform == "claude")
            .map(|t| (t.id.clone(), t.current_step.clone()))
            .collect();
        assert_eq!(running_ids.get("local_run").cloned().flatten().as_deref(), Some("Run cargo test"));
        assert_eq!(running_ids.get("local_start").cloned().flatten().as_deref(), Some("Starting"));
        assert!(!running_ids.contains_key("local_wait"));

        // While its background task is active, `local_unread` stays in `background` rather than entering `unread`.
        let bg = snap
            .background
            .iter()
            .find(|t| t.platform == "claude" && t.id == "local_unread")
            .expect("local_unread stays in background while bg-task-1 runs");
        assert_eq!(bg.current_step.as_deref(), Some("Watch deploy logs"));
        assert!(!snap.unread.iter().any(|t| t.platform == "claude" && t.id == "local_unread"));
        assert_eq!(
            snap.by_platform.get("claude").map(|c| (c.running, c.background, c.unread)),
            Some((2, 1, 0))
        );

        // Once the background task finishes, `local_unread` moves cleanly into `unread` with its preview fields.
        let mut updated_transcript = fs::read_to_string(project_dir.join("cli-unread.jsonl")).unwrap();
        updated_transcript.push_str(&format!(
            "{}\n",
            serde_json::json!({
                "type": "user",
                "timestamp": now_ms + 1_000,
                "origin": {"kind": "task-notification"},
                "message": {"content": "<task-notification><task-id>bg-task-1</task-id><status>completed</status></task-notification>"}
            })
        ));
        fs::write(project_dir.join("cli-unread.jsonl"), updated_transcript).unwrap();
        let snap_done = monitor.poll(&codex_root, &agy_root, &claude_root, now_ms + 2_000);
        assert!(snap_done.background.is_empty());
        let unread = snap_done.unread.iter().find(|t| t.platform == "claude" && t.id == "local_unread").unwrap();
        assert_eq!(unread.last_user_prompt.as_deref(), Some("Watch the deploy"));
        assert_eq!(unread.last_reply_preview.as_deref(), Some("Deploy watcher armed."));
        assert_eq!(unread.turn_duration_ms, Some(16_000));
        assert_eq!(snap_done.by_platform.get("claude").map(|c| (c.running, c.unread)), Some((2, 1)));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn antigravity_assistant_session_never_enters_unread_or_recent() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-agy-assistant-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("annotations")).unwrap();
        fs::create_dir_all(dir.join("assistant")).unwrap();
        fs::create_dir_all(dir.join("brain/agy-assistant/.system_generated/logs")).unwrap();
        fs::create_dir_all(dir.join("brain/worker-1/.system_generated/logs")).unwrap();

        let summary_conn = Connection::open(dir.join("conversation_summaries.db")).unwrap();
        summary_conn
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    preview TEXT NOT NULL,
                    step_count INTEGER NOT NULL,
                    last_modified_time TEXT NOT NULL,
                    last_user_input_time TEXT NOT NULL,
                    workspace_uris TEXT NOT NULL DEFAULT '[]',
                    status TEXT NOT NULL DEFAULT '',
                    agent_name TEXT NOT NULL DEFAULT '',
                    parent_conversation_id TEXT NOT NULL DEFAULT '',
                    nesting_depth INTEGER NOT NULL DEFAULT 0,
                    not_fully_idle INTEGER NOT NULL DEFAULT 0,
                    killed INTEGER NOT NULL DEFAULT 0
                );",
            )
            .unwrap();
        summary_conn
            .execute(
                "INSERT INTO conversation_summaries VALUES
                 ('agy-assistant', 'AGY助手', 'ok', 10, '2026-11-30 02:55:00+00:00', '2026-11-30 02:54:50+00:00', '[]', 'CASCADE_RUN_STATUS_RUNNING', '', '', 0, 1, 0),
                 ('worker-1', 'Worker Task', 'done', 8, '2026-11-30 02:55:00+00:00', '2026-11-30 02:54:00+00:00', '[]', 'CASCADE_RUN_STATUS_RUNNING', '', '', 0, 1, 0)",
                [],
            )
            .unwrap();
        fs::write(
            dir.join("annotations/agy-assistant.pbtxt"),
            "title:\"AGY助手\" last_user_view_time:{seconds:1796007200 nanos:0} pinned:true\n",
        )
        .unwrap();
        fs::write(
            dir.join("annotations/worker-1.pbtxt"),
            "title:\"Worker Task\" last_user_view_time:{seconds:1796007200 nanos:0}\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("background-tasks")).unwrap();
        let self_pid = std::process::id();
        // Legacy assistant snapshot files in `background-tasks/` must be ignored so the origin
        // session is never held back in ordinary `background` once its own turn finishes.
        fs::write(
            dir.join("background-tasks/assistant-bg-1.json"),
            format!(
                r#"{{"schema_version":1,"task_id":"assistant-bg-1","platform":"antigravity","thread_id":"worker-1","name":"蓝盾构建等待","activity":"助手托管 · 蓝盾构建等待","status":"running","pid":{self_pid},"created_at":"2026-11-30T02:54:00Z","started_at":"2026-11-30T02:54:00Z"}}"#
            ),
        )
        .unwrap();
        fs::write(
            dir.join("assistant/state.json"),
            format!(
                r#"{{"schemaVersion":1,"assistant":{{"enabled":true,"provider":"antigravity","sessionId":"agy-assistant"}},"backgroundTasks":{{"bg-1":{{"taskId":"bg-1","provider":"antigravity","originSessionId":"worker-1","name":"蓝盾构建等待","activity":"助手托管 · 蓝盾构建等待","cwd":"/tmp/demo","status":"running","startedAt":"2026-11-30T02:54:00Z","workerPid":{self_pid},"logPath":"/tmp/bg-1.log"}}}}}}"#
            ),
        )
        .unwrap();

        let codex_dir = dir.join("empty-codex");
        let claude_dir = dir.join("empty-claude");
        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.set_claude_support_dirs(Vec::new());
        monitor.set_app_state("antigravity", true, Some(1_796_000_000_000));

        // While running, `agy-assistant` sits in the pinned `assistant` slot (live) rather than
        // duplicating in `running`, `worker-1` shows in `running`, and `bg-1` shows in `assistant_tasks`.
        let t0 = 1_796_007_300_000;
        let snap_running = monitor.poll(&codex_dir, &dir, &claude_dir, t0);
        let pinned = snap_running.assistant.as_ref().expect("pinned assistant present");
        assert_eq!(pinned.id, "agy-assistant");
        assert_eq!(pinned.title, "AGY助手");
        assert!(pinned.is_running);
        assert_eq!(
            snap_running.running.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["worker-1"]
        );
        assert!(snap_running.background.is_empty());
        assert_eq!(snap_running.assistant_tasks.len(), 1);
        assert_eq!(snap_running.assistant_tasks[0].id, "bg-1");
        assert_eq!(snap_running.assistant_tasks[0].name, "蓝盾构建等待");
        assert_eq!(snap_running.assistant_tasks[0].origin_session_id.as_deref(), Some("worker-1"));
        assert_eq!(snap_running.assistant_tasks[0].origin_session_title.as_deref(), Some("Worker Task"));
        assert_eq!(snap_running.assistant_tasks[0].detail.as_deref(), Some("Worker Task"));
        assert!(snap_running.unread.is_empty());

        // Both sessions finish their turns while `bg-1` keeps running under assistant management:
        // `worker-1` enters `unread` ("done") cleanly without coupling to `bg-1`, while `bg-1` stays
        // in `assistant_tasks` and `agy-assistant` stays idle in the pinned slot.
        summary_conn
            .execute(
                "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0, last_modified_time = '2026-11-30 02:55:17+00:00'",
                [],
            )
            .unwrap();
        let snap_finished = monitor.poll(&codex_dir, &dir, &claude_dir, t0 + 20_000);
        assert_eq!(snap_finished.assistant.as_ref().map(|a| (a.id.as_str(), a.is_running)), Some(("agy-assistant", false)));
        assert!(snap_finished.background.is_empty());
        assert_eq!(snap_finished.unread.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["worker-1"]);
        assert_eq!(snap_finished.assistant_tasks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["bg-1"]);
        assert!(snap_finished.recent.is_empty());

        let snap_after_grace = monitor.poll(&codex_dir, &dir, &claude_dir, t0 + 25_000);
        assert_eq!(snap_after_grace.unread.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["worker-1"]);
        assert_eq!(snap_after_grace.assistant_tasks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["bg-1"]);
        assert!(snap_after_grace.recent.is_empty());

        // Once the assistant-managed task finishes, `assistant_tasks` clears automatically.
        fs::write(
            dir.join("assistant/state.json"),
            r#"{"schemaVersion":1,"assistant":{"enabled":true,"provider":"antigravity","sessionId":"agy-assistant"},"backgroundTasks":{"bg-1":{"taskId":"bg-1","provider":"antigravity","originSessionId":"worker-1","name":"蓝盾构建等待","status":"succeeded","startedAt":"2026-11-30T02:54:00Z"}}}"#,
        )
        .unwrap();
        let snap_bg_done = monitor.poll(&codex_dir, &dir, &claude_dir, t0 + 28_000);
        assert!(snap_bg_done.assistant_tasks.is_empty());
        assert_eq!(snap_bg_done.unread.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["worker-1"]);

        // Deactivating assistant clears the pinned slot without retroactively surfacing past assistant turns as unread.
        fs::write(
            dir.join("assistant/state.json"),
            r#"{"schemaVersion":1,"assistant":{"enabled":false,"provider":"antigravity","sessionId":"agy-assistant"}}"#,
        )
        .unwrap();
        let snap_deactivated = monitor.poll(&codex_dir, &dir, &claude_dir, t0 + 30_000);
        assert!(snap_deactivated.assistant.is_none());
        assert!(snap_deactivated.assistant_tasks.is_empty());
        assert_eq!(snap_deactivated.unread.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["worker-1"]);

        drop(summary_conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn antigravity_cache_expiry_alerts_respect_focus_reasons_and_dedup() {
        assert!(is_agy_cache_reminder_window_hm(10, 0));
        assert!(is_agy_cache_reminder_window_hm(22, 29));
        assert!(!is_agy_cache_reminder_window_hm(22, 30));
        assert!(!is_agy_cache_reminder_window_hm(9, 29));

        let dir = std::env::temp_dir().join(format!(
            "tokenbar-agy-cache-expiry-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let codex_dir = dir.join("codex");
        let claude_dir = dir.join("empty-claude");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&codex_dir).unwrap();
        fs::create_dir_all(dir.join("annotations")).unwrap();
        fs::create_dir_all(dir.join("brain/heavy-active/.system_generated/logs")).unwrap();
        fs::create_dir_all(dir.join("brain/one-off/.system_generated/logs")).unwrap();

        let now_s = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let now_ms = now_s * 1_000;
        let turn_s = now_s - 48 * 60;
        let turn_iso = chrono::DateTime::from_timestamp(turn_s, 0)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let sqlite_ts = chrono::DateTime::from_timestamp(turn_s, 0)
            .unwrap()
            .format("%Y-%m-%d %H:%M:%S+00:00")
            .to_string();

        let conn = Connection::open(dir.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time TEXT NOT NULL,
                last_user_input_time TEXT NOT NULL,
                workspace_uris TEXT NOT NULL DEFAULT '[]',
                status TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                nesting_depth INTEGER NOT NULL DEFAULT 0,
                not_fully_idle INTEGER NOT NULL DEFAULT 0,
                killed INTEGER NOT NULL DEFAULT 0
            );",
        )
        .unwrap();
        for (id, title) in [("heavy-active", "大上下文改造"), ("one-off", "单轮只读问答")] {
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, 'ok', 4, ?3, ?3, '[]', 'CASCADE_RUN_STATUS_IDLE', '', '', 0, 0, 0)",
                (id, title, &sqlite_ts),
            )
            .unwrap();
        }
        // Both viewed after turn completion (`one-off` has 1 turn & already read; `heavy-active` has 2 human turns without push).
        fs::write(
            dir.join("annotations/one-off.pbtxt"),
            format!("last_user_view_time: {{ seconds: {} }}", turn_s + 10),
        )
        .unwrap();
        fs::write(
            dir.join("annotations/heavy-active.pbtxt"),
            format!("last_user_view_time: {{ seconds: {} }}", turn_s + 20),
        )
        .unwrap();
        let heavy_t = dir.join("brain/heavy-active/.system_generated/logs/transcript.jsonl");
        fs::write(
            &heavy_t,
            format!(
                "{{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>第一步实现</USER_REQUEST>\"}}\n\
                 {{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{turn_iso}\",\"input_tokens\":5000,\"cache_read_tokens\":145000,\"content\":\"已完成第一步\"}}\n\
                 {{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>继续优化细节</USER_REQUEST>\"}}\n\
                 {{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{turn_iso}\",\"input_tokens\":6000,\"cache_read_tokens\":164000,\"content\":\"待确认\"}}\n"
            ),
        )
        .unwrap();
        let one_off_t = dir.join("brain/one-off/.system_generated/logs/transcript.jsonl");
        fs::write(
            &one_off_t,
            format!(
                "{{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>解释概念</USER_REQUEST>\"}}\n\
                 {{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{turn_iso}\",\"input_tokens\":130000,\"content\":\"解释完毕\"}}\n"
            ),
        )
        .unwrap();
        let mtime = std::fs::FileTimes::new()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(turn_s as u64));
        File::options().write(true).open(&heavy_t).unwrap().set_times(mtime).unwrap();
        File::options().write(true).open(&one_off_t).unwrap().set_times(mtime).unwrap();

        let state_file = dir.join("tracker.json");
        let mut monitor = DesktopTaskMonitor::new(Some(state_file.clone()));
        monitor.set_claude_support_dirs(Vec::new());
        monitor.set_app_state("antigravity", true, Some(now_ms - 3_600_000));
        // While Antigravity is in front showing `heavy-active`, skip without consuming dedup slot.
        monitor.record_foreground(Some("antigravity"), now_ms - 1_000);
        let _ = monitor.poll(&codex_dir, &dir, &claude_dir, now_ms);
        assert!(monitor.poll_agy_cache_expiry_with_window(&dir, now_ms, true).is_empty());

        // Switching away from Antigravity allows `heavy-active` to alert once; `one-off` stays skipped.
        monitor.record_foreground(None, now_ms + 1_000);
        let _ = monitor.poll(&codex_dir, &dir, &claude_dir, now_ms + 1_000);
        let alerts = monitor.poll_agy_cache_expiry_with_window(&dir, now_ms + 1_000, true);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].id, "heavy-active");
        assert_eq!(alerts[0].prompt_tokens, 170_000);
        assert_eq!(alerts[0].idle_minutes, 48);
        assert!(alerts[0].reasons.contains(&"multi_turn_active".to_string()));

        monitor.mark_agy_cache_expiry_notified(&alerts[0].id, alerts[0].last_turn_ms, true, now_ms + 1_000);
        let mut reloaded = DesktopTaskMonitor::new(Some(state_file));
        reloaded.set_claude_support_dirs(Vec::new());
        reloaded.set_app_state("antigravity", true, Some(now_ms - 3_600_000));
        reloaded.record_foreground(None, now_ms + 65_000);
        let _ = reloaded.poll(&codex_dir, &dir, &claude_dir, now_ms + 65_000);
        assert!(reloaded.poll_agy_cache_expiry_with_window(&dir, now_ms + 65_000, true).is_empty());

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn side_question_runs_lands_in_done_in_parallel_and_clears_via_open_or_parent_view() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-agy-side-question-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("annotations")).unwrap();
        fs::create_dir_all(dir.join("conversations")).unwrap();
        fs::create_dir_all(dir.join("brain/parent-1/.system_generated/logs")).unwrap();
        fs::create_dir_all(dir.join("brain/side-1/.system_generated/logs")).unwrap();
        fs::create_dir_all(dir.join("brain/side-cancel/.system_generated/logs")).unwrap();

        let db_path = dir.join("conversation_summaries.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time TEXT NOT NULL,
                last_user_input_time TEXT NOT NULL,
                workspace_uris TEXT NOT NULL DEFAULT '[]',
                status TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                nesting_depth INTEGER NOT NULL DEFAULT 0,
                not_fully_idle INTEGER NOT NULL DEFAULT 0,
                killed INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE conversation_parents (
                conversation_id TEXT PRIMARY KEY,
                parent_id TEXT NOT NULL
            ) WITHOUT ROWID;",
        )
        .unwrap();

        // Parent is actively running a foreground turn; user already viewed parent at 12:00:00Z (1796644800).
        let base_s: i64 = 1_796_644_800; // 2026-12-07T12:00:00Z
        let now_ms = (base_s + 60) * 1_000;
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (
                'parent-1', 'Parent Main Task', 'working', 20,
                '2026-12-07 12:00:30+00:00', '2026-12-07 12:00:05+00:00',
                '[\"file:///tmp/tokenbar\"]', 'CASCADE_RUN_STATUS_RUNNING',
                '', '', 0, 1, 0
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_parents VALUES ('side-1', 'parent-1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_parents VALUES ('side-cancel', 'parent-1')",
            [],
        )
        .unwrap();
        fs::write(
            dir.join("annotations/parent-1.pbtxt"),
            format!(
                "title:\"Parent Main Task\" last_user_view_time:{{seconds:{base_s} nanos:0}} \
                 side_question_cascade_ids:\"side-1\" side_question_cascade_ids:\"side-cancel\" \
                 side_question_titles:{{key:\"side-1\" value:\"Parallel Log Check\"}}\n"
            ),
        )
        .unwrap();
        fs::write(
            dir.join("annotations/side-1.pbtxt"),
            "title:\"排查客户端日志异常\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("annotations/side-cancel.pbtxt"),
            "title:\"已取消的侧边提问\"\n",
        )
        .unwrap();

        // Phase 1: `side-1` is running in parallel with `parent-1`, while `side-cancel` was cancelled (status=6).
        let side_db = Connection::open(dir.join("conversations/side-1.db")).unwrap();
        side_db
            .execute_batch(
                "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER NOT NULL);
                 INSERT INTO steps VALUES (10, 3), (11, 2);",
            )
            .unwrap();
        let cancel_db = Connection::open(dir.join("conversations/side-cancel.db")).unwrap();
        cancel_db
            .execute_batch(
                "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER NOT NULL);
                 INSERT INTO steps VALUES (10, 3), (11, 6);",
            )
            .unwrap();
        drop(cancel_db);
        fs::write(
            dir.join("brain/side-1/.system_generated/logs/transcript.jsonl"),
            "{\"step_index\":10,\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T12:00:10Z\",\"content\":\"<USER_REQUEST>帮我看下日志</USER_REQUEST>\"}\n\
             {\"step_index\":11,\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T12:00:12Z\",\"tool_calls\":[{\"name\":\"update_focus\",\"args\":{\"focus\":\"\\\"检查 XLOG 报错\\\"\"}}]}\n",
        )
        .unwrap();
        fs::write(
            dir.join("brain/side-cancel/.system_generated/logs/transcript.jsonl"),
            "{\"step_index\":10,\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T12:00:15Z\",\"content\":\"<USER_REQUEST>取消测试</USER_REQUEST>\"}\n",
        )
        .unwrap();

        let codex_dir = dir.join("empty-codex");
        let claude_dir = dir.join("empty-claude");
        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.set_claude_support_dirs(Vec::new());
        monitor.set_app_state("antigravity", true, Some((base_s - 600) * 1_000));
        monitor.record_foreground(None, now_ms - 10_000);

        let snap_run = monitor.poll(&codex_dir, &dir, &claude_dir, now_ms);
        assert!(snap_run.unread.is_empty());
        assert_eq!(snap_run.running.len(), 2);
        let side_running = snap_run.running.iter().find(|t| t.id == "side-1").expect("side-1 running");
        assert_eq!(side_running.title, "Side · 排查客户端日志异常");
        assert_eq!(side_running.current_step.as_deref(), Some("检查 XLOG 报错"));
        assert_eq!(resolve_antigravity_navigation_id(&dir, "side-1"), "parent-1");

        // Phase 2: `side-1` finishes while `parent-1` is STILL running in foreground!
        side_db
            .execute_batch("UPDATE steps SET status = 3 WHERE idx = 11; INSERT INTO steps VALUES (12, 3), (13, 3);")
            .unwrap();
        let phase1_lines = "{\"step_index\":10,\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T12:00:10Z\",\"content\":\"<USER_REQUEST>帮我看下日志</USER_REQUEST>\"}\n\
             {\"step_index\":11,\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T12:00:12Z\",\"tool_calls\":[{\"name\":\"update_focus\",\"args\":{\"focus\":\"\\\"检查 XLOG 报错\\\"\"}}]}\n";
        let phase2_lines = format!(
            "{phase1_lines}\
             {{\"step_index\":12,\"type\":\"GENERIC\",\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T12:00:35Z\",\"content\":\"ok\"}}\n\
             {{\"step_index\":13,\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T12:00:40Z\",\"content\":\"定位到服务端未下发中间进度\"}}\n"
        );
        fs::write(
            dir.join("brain/side-1/.system_generated/logs/transcript.jsonl"),
            &phase2_lines,
        )
        .unwrap();

        let snap_done = monitor.poll(&codex_dir, &dir, &claude_dir, now_ms + 5_000);
        assert_eq!(snap_done.running.len(), 1);
        assert_eq!(snap_done.running[0].id, "parent-1");
        assert_eq!(snap_done.unread.len(), 1);
        assert_eq!(snap_done.unread[0].id, "side-1");
        assert_eq!(snap_done.unread[0].parent_id.as_deref(), Some("parent-1"));
        assert_eq!(snap_done.unread[0].title, "Side · 排查客户端日志异常");
        assert_eq!(snap_done.unread[0].last_user_prompt.as_deref(), Some("帮我看下日志"));
        assert_eq!(
            snap_done.unread[0].last_reply_preview.as_deref(),
            Some("定位到服务端未下发中间进度")
        );

        // Phase 3: Clicking `side-1` in TokenBar clears it from Done.
        monitor.mark_opened("antigravity", "side-1", now_ms + 6_000);
        let snap_opened = monitor.poll(&codex_dir, &dir, &claude_dir, now_ms + 7_000);
        assert!(snap_opened.unread.is_empty());

        // Phase 4: A second turn in the same `side-1` spawns a subagent while `side-1` waits;
        // `side-1` stays Running (not prematurely Done) until subagent finishes and `side-1` replies.
        let turn2_s = base_s + 120;
        conn.execute(
            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0 WHERE conversation_id = 'parent-1'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (
                'side-sub-1', '', '', 5,
                '2026-12-07 12:01:55+00:00', '0001-01-01 00:00:00+00:00',
                '[\"file:///tmp/tokenbar\"]', 'CASCADE_RUN_STATUS_RUNNING',
                'research', 'side-1', 2, 1, 0
            )",
            [],
        )
        .unwrap();
        fs::create_dir_all(dir.join("brain/side-1/.system_generated/subagents")).unwrap();
        fs::write(
            dir.join("brain/side-1/.system_generated/subagents/side-sub-1.json"),
            r#"{"conversationId":"side-sub-1","subagentDescriptor":{"typeName":"research","role":"Whitelist Auditor"},"state":"SUBAGENT_STATE_ALIVE"}"#,
        )
        .unwrap();
        let phase4_running = format!(
            "{phase2_lines}\
             {{\"step_index\":14,\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T12:01:50Z\",\"content\":\"<USER_REQUEST>顺便查下实验白名单</USER_REQUEST>\"}}\n\
             {{\"step_index\":15,\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T12:01:52Z\",\"content\":\"正在拉起调研子代理\"}}\n"
        );
        side_db
            .execute_batch("INSERT INTO steps VALUES (14, 3), (15, 3);")
            .unwrap();
        fs::write(
            dir.join("brain/side-1/.system_generated/logs/transcript.jsonl"),
            &phase4_running,
        )
        .unwrap();
        let snap_delegated = monitor.poll(&codex_dir, &dir, &claude_dir, (turn2_s - 2) * 1_000);
        assert!(snap_delegated.unread.iter().all(|t| t.id != "side-1"));
        let side_delegated = snap_delegated
            .running
            .iter()
            .find(|t| t.id == "side-1")
            .expect("side-1 kept running by its subagent");
        assert_eq!(
            side_delegated.current_step.as_deref(),
            Some("Subagent · Whitelist Auditor")
        );

        // Subagent finishes and `side-1` emits its final reply -> lands in Done again.
        conn.execute(
            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0 WHERE conversation_id = 'side-sub-1'",
            [],
        )
        .unwrap();
        side_db
            .execute_batch("INSERT INTO steps VALUES (16, 3);")
            .unwrap();
        fs::write(
            dir.join("brain/side-1/.system_generated/logs/transcript.jsonl"),
            format!(
                "{phase4_running}\
                 {{\"step_index\":16,\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T12:02:00Z\",\"content\":\"实验白名单配置正常\"}}\n"
            ),
        )
        .unwrap();
        let snap_turn2 = monitor.poll(&codex_dir, &dir, &claude_dir, (turn2_s + 10) * 1_000);
        let side_unread = snap_turn2.unread.iter().find(|t| t.id == "side-1").expect("side-1 turn2 unread");
        assert_eq!(side_unread.last_reply_preview.as_deref(), Some("实验白名单配置正常"));

        // User views `parent-1` in Antigravity -> parent annotation `last_user_view_time` advances past turn 2.
        let view_after_s = turn2_s + 15;
        fs::write(
            dir.join("annotations/parent-1.pbtxt"),
            format!(
                "title:\"Parent Main Task\" last_user_view_time:{{seconds:{view_after_s} nanos:0}} \
                 side_question_cascade_ids:\"side-1\" side_question_cascade_ids:\"side-cancel\"\n"
            ),
        )
        .unwrap();
        monitor.record_foreground(Some("antigravity"), view_after_s * 1_000);
        let snap_cleared = monitor.poll(&codex_dir, &dir, &claude_dir, (view_after_s + 5) * 1_000);
        assert!(snap_cleared.unread.iter().all(|t| t.id != "side-1"));

        drop(side_db);
        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_unseen_view_does_not_resurrect_already_read_side_question() {
        let base_s: i64 = 1_796_886_720; // 2026-12-10T07:12:00Z
        let old_side_s: i64 = base_s - 21 * 3_600;
        let mut tracker = AgyTracker::restore(None);

        let make_sessions = |parent_view_ms: i64,
                             parent_mod_s: i64,
                             parent_working: bool,
                             other_view_ms: i64|
         -> HashMap<String, AgySession> {
            let mut map = HashMap::new();
            map.insert(
                "parent-1".to_string(),
                AgySession {
                    id: "parent-1".to_string(),
                    title: Some("Parent Main Task".to_string()),
                    last_modified_ms: Some(parent_mod_s * 1_000),
                    last_modified_s: parent_mod_s,
                    last_user_input_ms: Some((base_s - 90) * 1_000),
                    last_user_view_ms: Some(parent_view_ms),
                    last_user_view_s: Some(parent_view_ms / 1_000),
                    has_annotation: true,
                    active_status: parent_working,
                    not_fully_idle: parent_working,
                    ..Default::default()
                },
            );
            map.insert(
                "side-old".to_string(),
                AgySession {
                    id: "side-old".to_string(),
                    parent_conversation_id: Some("parent-1".to_string()),
                    title: Some("Side · Old Read Question".to_string()),
                    last_modified_ms: Some(old_side_s * 1_000),
                    last_modified_s: old_side_s,
                    last_user_input_ms: Some((old_side_s - 15) * 1_000),
                    last_user_view_ms: Some(parent_view_ms),
                    last_user_view_s: Some(parent_view_ms / 1_000),
                    has_annotation: true,
                    ..Default::default()
                },
            );
            map.insert(
                "side-unread".to_string(),
                AgySession {
                    id: "side-unread".to_string(),
                    parent_conversation_id: Some("parent-1".to_string()),
                    title: Some("Side · Fresh Unread Question".to_string()),
                    last_modified_ms: Some((base_s + 5) * 1_000),
                    last_modified_s: base_s + 5,
                    last_user_input_ms: Some((base_s + 1) * 1_000),
                    last_user_view_ms: Some(parent_view_ms),
                    last_user_view_s: Some(parent_view_ms / 1_000),
                    has_annotation: true,
                    ..Default::default()
                },
            );
            map.insert(
                "other-1".to_string(),
                AgySession {
                    id: "other-1".to_string(),
                    title: Some("Other Task".to_string()),
                    last_modified_ms: Some((base_s - 60) * 1_000),
                    last_modified_s: base_s - 60,
                    last_user_view_ms: Some(other_view_ms),
                    last_user_view_s: Some(other_view_ms / 1_000),
                    has_annotation: true,
                    ..Default::default()
                },
            );
            map
        };

        // 1. Baseline: `parent-1` is running, `side-old` was read 21h ago, `side-unread` just finished.
        let running = HashSet::from(["parent-1".to_string()]);
        let empty = HashSet::new();
        let s1 = make_sessions(base_s * 1_000, base_s + 10, true, (base_s - 30) * 1_000);
        let u1 = tracker.update(&s1, &running, &empty, false, (base_s + 10) * 1_000);
        assert!(u1.contains("side-unread"));
        assert!(!u1.contains("side-old"));

        // 2. User opens `other-1` via TokenBar; Antigravity rewrites outgoing `parent-1` view time.
        //    `parent-1` gets `unseen_view_millis`, which must NOT resurrect `side-old` while keeping `side-unread`.
        let switch_ms = (base_s + 15) * 1_000;
        tracker.mark_viewed("other-1", switch_ms, switch_ms, true);
        let s2 = make_sessions(switch_ms + 200, base_s + 14, true, switch_ms + 300);
        let u2 = tracker.update(&s2, &running, &empty, true, switch_ms + 500);
        assert!(tracker.state.unseen_view_millis.contains_key("parent-1"));
        assert!(!u2.contains("side-old"), "read side question must not resurrect on parent unseenViewMillis");
        assert!(u2.contains("side-unread"), "genuinely unread side question must stay unread");

        // 3. `parent-1` finishes in background and rewrites `last_user_view_time` again.
        //    `parent-1` and `side-unread` both stay unread; `side-old` stays read.
        let bg_view_ms = (base_s + 25) * 1_000;
        let s3 = make_sessions(bg_view_ms, base_s + 24, false, switch_ms + 300);
        let u3 = tracker.update(&s3, &empty, &empty, false, bg_view_ms + 500);
        assert!(u3.contains("parent-1"));
        assert!(u3.contains("side-unread"));
        assert!(!u3.contains("side-old"));

        // 4. User genuinely views `parent-1` -> both `parent-1` and `side-unread` clear.
        let real_view_ms = (base_s + 30) * 1_000;
        let s4 = make_sessions(real_view_ms, base_s + 24, false, switch_ms + 300);
        let u4 = tracker.update(&s4, &empty, &empty, true, real_view_ms + 500);
        assert!(u4.is_empty());
    }

    #[test]
    fn assistant_gate_holds_unread_as_reviewing_until_approved_and_silences_assistant() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-assistant-gate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let gate_path = dir.join("assistant-gate.json");
        let empty = dir.join("empty");

        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.set_claude_support_dirs(Vec::new());
        monitor.set_assistant_gate_path(gate_path.clone());

        // Seed unread tasks on codex ("w1" worker, "ast" assistant) via monitor state
        monitor.accept(
            "codex",
            vec![unread("codex", "w1", 10_000), unread("codex", "ast", 11_000)],
            None,
            12_000,
        );

        // 1. Reviewing gate withholds "w1" from unread and moves it to foreground running; "silent" hides "ast".
        fs::write(
            &gate_path,
            serde_json::json!({
                "schemaVersion": 1,
                "assistant": { "enabled": true, "provider": "codex", "sessionId": "ast" },
                "gates": {
                    "codex/w1": {
                        "platform": "codex",
                        "sessionId": "w1",
                        "status": "reviewing",
                        "activity": "助手审阅中…",
                        "turnCompletedAtMs": 10_000,
                        "updatedAtMs": 10_500,
                        "expiresAtMs": 60_000
                    },
                    "codex/ast": {
                        "platform": "codex",
                        "sessionId": "ast",
                        "status": "silent",
                        "updatedAtMs": 11_500,
                        "expiresAtMs": 60_000
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let snap1 = monitor.poll(&empty, &empty, &empty, 15_000);
        assert!(snap1.unread.is_empty());
        assert_eq!(snap1.running.len(), 1);
        assert_eq!(snap1.running[0].id, "w1");
        assert_eq!(snap1.running[0].current_step.as_deref(), Some("助手审阅中…"));

        // 2. Assistant approves "w1" -> immediately moves to unread card, while "ast" stays silent!
        fs::write(
            &gate_path,
            serde_json::json!({
                "schemaVersion": 1,
                "assistant": { "enabled": true, "provider": "codex", "sessionId": "ast" },
                "gates": {
                    "codex/w1": {
                        "platform": "codex",
                        "sessionId": "w1",
                        "status": "approved",
                        "updatedAtMs": 20_000,
                        "expiresAtMs": 90_000
                    },
                    "codex/ast": {
                        "platform": "codex",
                        "sessionId": "ast",
                        "status": "silent",
                        "updatedAtMs": 11_500,
                        "expiresAtMs": 60_000
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let snap2 = monitor.poll(&empty, &empty, &empty, 21_000);
        assert!(snap2.running.is_empty());
        assert_eq!(snap2.unread.len(), 1);
        assert_eq!(snap2.unread[0].id, "w1");
        assert!(snap2.recent.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
