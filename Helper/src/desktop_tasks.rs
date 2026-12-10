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

const PLATFORMS: [&str; 2] = ["antigravity", "codex"];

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
    has_baseline: bool,
    pending_open: Option<PendingOpen>,
    waiting: HashSet<String>,
    sessions: HashMap<String, AgySession>,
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
        self.state.shown_session_id = Some(id.to_string());
        if !(changed || force || newer_than_last || self.state.focus_changes.is_empty()) {
            return;
        }
        self.state.focus_changes.retain(|c| now_ms - c.at_ms < VISIT_HISTORY_MS);
        self.state.focus_changes.push(FocusChange {
            session_id: Some(id.to_string()),
            at_ms,
        });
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

    fn update(
        &mut self,
        sessions: &HashMap<String, AgySession>,
        active_running: &HashSet<String>,
        waiting: &HashSet<String>,
        antigravity_active: bool,
        now_ms: i64,
    ) -> HashSet<String> {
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
                    if self.state.focus_changes.is_empty() {
                        self.state.focus_changes.push(FocusChange { session_id: Some(id), at_ms: at });
                    }
                }
            }
        } else {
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
                            *entry = (*entry).max(current_view);
                        }
                    } else {
                        self.state.unseen_view_millis.remove(id);
                        if !session.marked_as_unread {
                            self.state.waiting_unread_ids.remove(id);
                        }
                        if !is_working && session.last_modified_s > 0 {
                            let viewed = self.state.viewed_seconds.entry(id.clone()).or_insert(0);
                            *viewed = (*viewed).max(session.last_modified_s);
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
        for id in waiting.difference(&self.waiting) {
            if sessions.get(id).is_some_and(|s| !is_shown_in_foreground(s)) {
                self.state.waiting_unread_ids.insert(id.clone());
            }
        }
        let unseen_for_waiting = self.state.unseen_view_millis.clone();
        self.state.waiting_unread_ids.retain(|id| {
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
                unseen_for_waiting.get(id).copied(),
            );
            let viewed = annotation_s.max(self.state.viewed_seconds.get(id).copied().unwrap_or(0));
            viewed < session.last_modified_s
        });

        if self.has_baseline && antigravity_active && active_shown.is_some() {
            for (id, session) in sessions.iter().filter(|(_, s)| !s.archived) {
                if is_shown_in_foreground(session)
                    && !active_running.contains(id)
                    && session.last_modified_s > 0
                {
                    let viewed = self.state.viewed_seconds.entry(id.clone()).or_insert(0);
                    *viewed = (*viewed).max(session.last_modified_s);
                    self.state.unseen_view_millis.remove(id);
                }
            }
        }

        self.sessions = sessions.clone();
        self.waiting = waiting.clone();
        self.state.progress = sessions
            .iter()
            .map(|(id, s)| {
                (
                    id.clone(),
                    AgyProgress {
                        last_modified_seconds: s.last_modified_s,
                        is_working: active_running.contains(id),
                        last_focus_millis: Some(s.focus_ms(true)),
                    },
                )
            })
            .collect();
        let viewed_snapshot = self.state.viewed_seconds.clone();
        self.state.unseen_view_millis.retain(|id, unseen| {
            let Some(session) = sessions.get(id).filter(|s| !s.archived) else {
                return false;
            };
            let view = session.focus_ms(false);
            view > 0
                && view <= *unseen
                && viewed_snapshot.get(id).copied().unwrap_or(0) < session.last_modified_s
        });
        let unseen_snapshot = self.state.unseen_view_millis.clone();
        self.state.viewed_seconds.retain(|id, viewed| {
            let Some(session) = sessions.get(id).filter(|s| !s.archived) else {
                return false;
            };
            Self::effective_annotation_view_s(session, unseen_snapshot.get(id).copied()) < *viewed
        });
        self.state.focus_changes.retain(|c| now_ms - c.at_ms < VISIT_HISTORY_MS);
        self.has_baseline = true;

        sessions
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
                }
                let annotation_s = Self::effective_annotation_view_s(
                    session,
                    self.state.unseen_view_millis.get(id).copied(),
                );
                let viewed = annotation_s.max(self.state.viewed_seconds.get(id).copied().unwrap_or(0));
                (session.last_modified_s > viewed).then(|| id.clone())
            })
            .collect()
    }

    /// The user opened (or dismissed) the conversation from TokenBar.
    fn mark_viewed(&mut self, id: &str, effective_ms: i64, now_ms: i64, open_switch: bool) {
        let modified = self.sessions.get(id).map_or(0, |s| s.last_modified_s);
        let viewed = self.state.viewed_seconds.entry(id.to_string()).or_insert(0);
        *viewed = (*viewed).max(modified.max(effective_ms.div_euclid(1000)));
        self.state.unseen_view_millis.remove(id);
        self.state.waiting_unread_ids.remove(id);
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
    /// Tasks dismissed in TokenBar ("全部已读" / ×), keyed by `platform/id`, with the
    /// completion time they were dismissed at. A newer turn shows the task again.
    dismissed: BTreeMap<String, i64>,
    read_history: Vec<DesktopRecentTask>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    agy_cache_notified: BTreeMap<String, i64>,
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

#[derive(Debug, Clone, Default)]
struct AppState {
    running: bool,
    launched_at_ms: Option<i64>,
}

pub struct DesktopTaskMonitor {
    state_path: Option<PathBuf>,
    agy: AgyTracker,
    dismissed: BTreeMap<String, i64>,
    read_history: Vec<DesktopRecentTask>,
    last_saved: Vec<u8>,

    foreground_platform: Option<String>,
    apps: HashMap<String, AppState>,
    visits: HashMap<String, Vec<Visit>>,
    reported: HashMap<String, Vec<DesktopUnreadTask>>,
    held: HashMap<String, HashMap<String, HeldTask>>,
    existing: HashMap<String, Option<HashSet<String>>>,
    opened_at: HashMap<String, HashMap<String, i64>>,
    opens: HashMap<String, Vec<(String, i64)>>,
    running_ids: HashMap<String, HashSet<String>>,
    previous: DesktopTaskSnapshot,
    finished_turns: HashMap<String, (DesktopRecentTask, i64)>,

    pbtxt_cache: HashMap<PathBuf, (FileStamp, PbtxtAnnotation)>,
    agy_turns: HashMap<PathBuf, AgyTurnProgress>,
    agy_backgrounds: HashMap<PathBuf, AgyBackgroundProgress>,
    agy_background_ids: HashSet<String>,
    agy_subagent_cache: HashMap<PathBuf, (FileStamp, AgySubagentMeta)>,
    agy_swarm_cache: HashMap<PathBuf, (FileStamp, AgySwarmManifest)>,
    agy_assistant_cache: Option<(PathBuf, Option<FileStamp>, AgyAssistantParsedState)>,
    active_agy_assistant_id: Option<String>,
    agy_cache_notified: BTreeMap<String, i64>,
    agy_cache_in_flight: HashMap<String, (i64, i64)>,
    agy_cache_signals: HashMap<PathBuf, (FileStamp, AgyCacheSignals)>,
    last_agy_cache_scan_ms: Option<i64>,
    codex_turns: HashMap<PathBuf, CodexTurnProgress>,
    codex_previews: HashMap<PathBuf, (FileStamp, CodexPreview)>,
    codex_unread_cache: Option<(PathBuf, FileStamp, HashSet<String>)>,
    codex_activity_ms: HashMap<String, i64>,
    codex_identity_cache: Option<(PathBuf, Option<FileStamp>, Option<String>)>,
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
            agy: AgyTracker::restore(persisted.antigravity),
            dismissed: persisted.dismissed,
            read_history: persisted.read_history,
            last_saved,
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
            agy_turns: HashMap::new(),
            agy_backgrounds: HashMap::new(),
            agy_background_ids: HashSet::new(),
            agy_subagent_cache: HashMap::new(),
            agy_swarm_cache: HashMap::new(),
            agy_assistant_cache: None,
            active_agy_assistant_id: None,
            agy_cache_notified: persisted.agy_cache_notified,
            agy_cache_in_flight: HashMap::new(),
            agy_cache_signals: HashMap::new(),
            last_agy_cache_scan_ms: None,
            codex_turns: HashMap::new(),
            codex_previews: HashMap::new(),
            codex_unread_cache: None,
            codex_activity_ms: HashMap::new(),
            codex_identity_cache: None,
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
        if platform == "antigravity" {
            let opens = self.opens.entry(platform.to_string()).or_default();
            opens.retain(|(_, at)| now_ms - at < VISIT_HISTORY_MS);
            opens.push((focus_id, now_ms));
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
        self.dismissed.insert(task_key(platform, id), completed);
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

    pub fn poll(&mut self, codex_root: &Path, antigravity_root: &Path, now_ms: i64) -> DesktopTaskSnapshot {
        let mut active: Vec<DesktopRunningTask> = Vec::new();
        let mut pinned_assistant: Option<DesktopPinnedAssistant> = None;
        let mut assistant_tasks: Vec<DesktopAssistantTask> = Vec::new();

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
            self.accept("antigravity", unread, Some(existing), now_ms);
        }
        if let Some((unread, running)) = self.collect_codex(codex_root, now_ms) {
            self.running_ids.insert(
                "codex".into(),
                running.iter().filter(|t| !t.is_background).map(|t| t.id.clone()).collect(),
            );
            active.extend(running);
            self.accept("codex", unread, None, now_ms);
        }

        let mut unread: Vec<DesktopUnreadTask> = PLATFORMS
            .iter()
            .flat_map(|p| self.publish(p, now_ms))
            .collect();
        let dismissed = &self.dismissed;
        unread.retain(|t| {
            dismissed
                .get(&task_key(&t.platform, &t.id))
                .is_none_or(|&at| t.completed_at_ms > at)
        });

        active.sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms).then_with(|| a.id.cmp(&b.id)));
        let blocking_keys: HashSet<String> = active
            .iter()
            .filter(|t| !t.is_background || t.blocks_completion)
            .map(|t| task_key(&t.platform, &t.id))
            .collect();
        let running: Vec<DesktopRunningTask> = active.iter().filter(|t| !t.is_background).cloned().collect();
        let assistant_key = pinned_assistant
            .as_ref()
            .map(|a| task_key(&a.platform, &a.id));
        unread.retain(|t| {
            let key = task_key(&t.platform, &t.id);
            !blocking_keys.contains(&key) && assistant_key.as_deref() != Some(key.as_str())
        });
        unread.sort_by(|a, b| b.completed_at_ms.cmp(&a.completed_at_ms).then_with(|| a.id.cmp(&b.id)));
        let unread_keys: HashSet<String> = unread.iter().map(|t| task_key(&t.platform, &t.id)).collect();
        let background: Vec<DesktopRunningTask> = active
            .iter()
            .filter(|t| t.is_background && !unread_keys.contains(&task_key(&t.platform, &t.id)))
            .cloned()
            .collect();

        // Drop dismissals that no longer match a reported or held task.
        let live: HashSet<String> = PLATFORMS
            .iter()
            .flat_map(|p| {
                let reported = self.reported.get(*p).into_iter().flatten().map(move |t| task_key(p, &t.id));
                let held = self.held.get(*p).into_iter().flat_map(|h| h.keys()).map(move |id| task_key(p, id));
                reported.chain(held).collect::<Vec<_>>()
            })
            .collect();
        self.dismissed.retain(|key, _| live.contains(key));

        let mut by_platform = BTreeMap::new();
        for platform in PLATFORMS {
            by_platform.insert(platform.to_string(), DesktopPlatformCounts::default());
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
        snapshot.recent = self.recording_reads(&snapshot, now_ms);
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
        self.agy_cache_notified.retain(|_, &mut ms| ms >= cutoff);
        let prev = self.agy_cache_notified.get(session_id).copied().unwrap_or(0);
        if last_turn_ms > prev {
            self.agy_cache_notified.insert(session_id.to_string(), last_turn_ms);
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
        let sessions = self.agy.sessions.clone();
        let mut repo_cache = HashMap::new();
        let mut alerts = Vec::new();

        for (id, session) in &sessions {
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
    fn accept(&mut self, platform: &str, tasks: Vec<DesktopUnreadTask>, existing: Option<HashSet<String>>, now_ms: i64) {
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
        let focus: Option<Vec<FocusChange>> = (platform == "antigravity"
            && !self.agy.state.focus_changes.is_empty())
        .then(|| self.agy.state.focus_changes.clone());
        let existing = self.existing.get(platform).cloned().flatten();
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
            self.read_history = history;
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
        let Some(path) = self.state_path.clone() else {
            return;
        };
        let persisted = PersistedState {
            antigravity: Some(self.agy.state.clone()),
            dismissed: self.dismissed.clone(),
            read_history: self.read_history.clone(),
            agy_cache_notified: self.agy_cache_notified.clone(),
        };
        let Ok(bytes) = serde_json::to_vec(&persisted) else {
            return;
        };
        if bytes == self.last_saved {
            return;
        }
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("tmp");
        if fs::write(&tmp, &bytes).is_ok() && fs::rename(&tmp, &path).is_ok() {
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
        HashSet<String>,
        Vec<DesktopRunningTask>,
        Option<DesktopPinnedAssistant>,
        Vec<DesktopAssistantTask>,
    )> {
        let mut followed = HashSet::new();
        let sessions = self.read_antigravity_sessions(root, now_ms, &mut followed)?;
        let brain = root.join("brain");
        let app = self.app("antigravity");
        let external_bg = if app.running {
            self.read_external_background_tasks(root, "antigravity", now_ms)
        } else {
            HashMap::new()
        };
        let mut running = Vec::new();
        let mut foreground_ids = HashSet::new();
        let mut waiting = HashSet::new();
        let mut next_background_ids = HashSet::new();
        let mut blocking_background_ids = HashSet::new();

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
            let transcript = agy_transcript(&brain, &session.id);
            let stamp = file_stamp(&transcript);
            let title = session_title(session.title.as_deref(), session.preview.as_deref(), "Antigravity 会话");
            let workspace_label = session
                .workspace_path
                .as_deref()
                .and_then(workspace_basename)
                .map(str::to_string);
            let mut activity = None;
            if let Some(stamp) = &stamp {
                followed.insert(transcript.clone());
                let turn = self.agy_turn(&transcript, stamp.len);
                if session.active_status && turn.waiting {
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
                if session.active_status || session.has_active_delegation {
                    activity = turn.activity();
                }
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

            // Do not gate behind `session.not_fully_idle`: `IsDaemon: true` tasks set
            // `not_fully_idle = 0` on the summary row while keeping `steps.status = 2`.
            let db_running_steps = self.read_agy_running_steps(root, &session.id);
            let db_background = if db_running_steps.is_empty() {
                None
            } else {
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
        self.agy_background_ids = next_background_ids;

        let active_running_ids: HashSet<String> = foreground_ids
            .union(&blocking_background_ids)
            .cloned()
            .collect();
        let active = self.was_active_since("antigravity", self.previous.generated_at_ms);
        let mut unread_ids = self.agy.update(&sessions, &active_running_ids, &waiting, active, now_ms);
        let cancelled_ids: Vec<String> = unread_ids
            .iter()
            .filter(|id| {
                !waiting.contains(*id)
                    && !sessions.get(*id).is_some_and(|s| s.marked_as_unread)
                    && self
                        .read_agy_step_summary(root, id)
                        .is_some_and(|(_, last_status, _)| matches!(last_status, Some(6 | 12)))
            })
            .cloned()
            .collect();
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
            self.agy.mark_viewed(aid, now_ms, now_ms, false);
        }
        let pinned_assistant = assistant_state.assistant.map(|(aid, configured_title)| {
            let session = sessions.get(&aid);
            let running_task = running.iter().find(|t| t.id == aid);
            let workspace_path = running_task
                .and_then(|t| t.workspace_path.clone())
                .or_else(|| session.and_then(|s| s.workspace_path.clone()));
            let workspace_label = workspace_path
                .as_deref()
                .and_then(workspace_basename)
                .map(str::to_string);
            DesktopPinnedAssistant {
                id: aid,
                platform: "antigravity".into(),
                title: session
                    .and_then(|s| s.title.clone())
                    .or(configured_title)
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
            let turn = file_stamp(&transcript)
                .map(|stamp| {
                    followed.insert(transcript.clone());
                    self.agy_turn(&transcript, stamp.len)
                })
                .unwrap_or_default();
            unread.push(DesktopUnreadTask {
                id: id.clone(),
                platform: "antigravity".into(),
                title: session_title(session.title.as_deref(), turn.prompt.as_deref(), "Antigravity 会话"),
                workspace_path: session.workspace_path.clone(),
                workspace_label: session.workspace_path.as_deref().and_then(workspace_basename).map(str::to_string),
                completed_at_ms: session.last_modified_ms.or(turn.last_ms).unwrap_or(0),
                turn_duration_ms: turn.duration_ms(),
                last_user_prompt: turn.prompt.clone(),
                last_reply_preview: turn
                    .reply
                    .clone()
                    .or_else(|| turn.user_input.clone())
                    .or_else(|| session.preview.as_deref().and_then(|p| reply_summary(p))),
                parent_id: session.parent_conversation_id.clone(),
            });
        }
        self.agy_turns.retain(|p, _| followed.contains(p));
        self.agy_backgrounds.retain(|p, _| followed.contains(p));
        let existing = sessions
            .values()
            .filter(|s| !s.archived && assistant_id.as_deref() != Some(s.id.as_str()))
            .map(|s| s.id.clone())
            .collect();
        Some((unread, existing, running, pinned_assistant, assistant_tasks))
    }

    fn agy_turn(&mut self, path: &Path, len: u64) -> AgyTurn {
        if let Some(known) = self.agy_turns.get(path) {
            if known.offset == len {
                return known.turn.clone();
            }
            if known.offset < len {
                let next = advance_lines(path, known.offset, len, known.clone(), |progress, line| {
                    if line.contains("\"USER_INPUT\"")
                        || line.contains("\"PLANNER_RESPONSE\"")
                        || line.contains("\"GENERIC\"")
                    {
                        progress.turn.apply(line);
                    }
                });
                self.agy_turns.insert(path.to_path_buf(), next.clone());
                return next.turn;
            }
        }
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
        let progress = AgyTurnProgress { offset, turn };
        self.agy_turns.insert(path.to_path_buf(), progress.clone());
        progress.turn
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

    /// Returns `(has_running_steps, last_step_status, latest_db_mtime_ms)` for `conversations/<id>.db`.
    fn read_agy_step_summary(&self, root: &Path, id: &str) -> Option<(bool, Option<i64>, Option<i64>)> {
        if !is_safe_agy_id(id) {
            return None;
        }
        let db_path = root.join("conversations").join(format!("{id}.db"));
        let db_stamp = file_stamp(&db_path)?;
        let wal_stamp = file_stamp(&PathBuf::from(format!("{}-wal", db_path.display())));
        let latest_mtime_ms = Some(
            db_stamp
                .modified_ms
                .max(wal_stamp.as_ref().map_or(0, |s| s.modified_ms)),
        )
        .filter(|&ms| ms > 0);
        let conn = open_sqlite_readonly(&db_path)?;
        let cols = column_names(&conn, "steps");
        if !(cols.contains("idx") && cols.contains("status")) {
            return Some((false, None, latest_mtime_ms));
        }
        let last_status = conn
            .query_row("SELECT status FROM steps ORDER BY idx DESC LIMIT 1", [], |row| {
                row.get::<_, i64>(0)
            })
            .ok();
        let has_running = conn
            .query_row("SELECT 1 FROM steps WHERE status = 2 LIMIT 1", [], |row| {
                row.get::<_, i64>(0)
            })
            .is_ok();
        Some((has_running, last_status, latest_mtime_ms))
    }

    fn read_agy_running_steps(&self, root: &Path, id: &str) -> BTreeMap<i64, Option<i64>> {
        if !is_safe_agy_id(id) {
            return BTreeMap::new();
        }
        let db_path = root.join("conversations").join(format!("{id}.db"));
        if !db_path.is_file() {
            return BTreeMap::new();
        }
        let mut running = BTreeMap::new();
        if let Some(conn) = open_sqlite_readonly(&db_path) {
            let cols = column_names(&conn, "steps");
            if cols.contains("idx") && cols.contains("status") {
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
            }
        }
        running
    }

    fn agy_assistant_state_path(&self, root: &Path) -> Option<PathBuf> {
        let local = root.join("assistant/state.json");
        if local.is_file() {
            return Some(local);
        }
        let state_path = self.state_path.as_ref()?;
        if let Some(dir) = std::env::var_os("AGENT_ASSISTANT_HOME").filter(|s| !s.is_empty()) {
            let path = PathBuf::from(dir).join("state.json");
            if path.is_file() {
                return Some(path);
            }
        }
        if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
            let path = PathBuf::from(home).join(".gemini/antigravity/assistant/state.json");
            if path.is_file() {
                return Some(path);
            }
        }
        if let Some(gate) = std::env::var_os("TOKENBAR_ASSISTANT_GATE_PATH").filter(|s| !s.is_empty()) {
            let path = PathBuf::from(gate);
            if path.is_file() {
                return Some(path);
            }
        }
        if let Some(sibling) = state_path.parent().map(|p| p.join("assistant-gate.json")) {
            if sibling.is_file() {
                return Some(sibling);
            }
        }
        #[cfg(windows)]
        if let Some(appdata) = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA")) {
            let path = PathBuf::from(appdata).join("TokenBar/assistant-gate.json");
            if path.is_file() {
                return Some(path);
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(home) = std::env::var_os("HOME") {
            let path = PathBuf::from(home).join("Library/Application Support/TokenBar/assistant-gate.json");
            if path.is_file() {
                return Some(path);
            }
        }
        None
    }

    fn read_agy_assistant_state(&mut self, root: &Path) -> AgyAssistantParsedState {
        let Some(path) = self.agy_assistant_state_path(root) else {
            self.agy_assistant_cache = None;
            return AgyAssistantParsedState::default();
        };
        let stamp = file_stamp(&path);
        if let Some((cached_path, cached_stamp, cached_state)) = &self.agy_assistant_cache {
            if cached_path == &path && cached_stamp == &stamp {
                return cached_state.clone();
            }
        }
        let parsed = stamp
            .as_ref()
            .filter(|s| s.len <= 1024 * 1024)
            .and_then(|_| fs::read(&path).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .map(|json| parse_agy_assistant_state(&json))
            .unwrap_or_default();
        self.agy_assistant_cache = Some((path, stamp, parsed.clone()));
        parsed
    }

    fn external_background_tasks_dir(&self, root: &Path) -> Option<PathBuf> {
        let local = root.join("background-tasks");
        if local.is_dir() {
            return Some(local);
        }
        let state_path = self.state_path.as_ref()?;
        if let Some(dir) = std::env::var_os("TOKENBAR_BACKGROUND_TASKS_DIR").filter(|s| !s.is_empty()) {
            let path = PathBuf::from(dir);
            if path.is_dir() {
                return Some(path);
            }
        }
        if let Some(sibling) = state_path.parent().map(|p| p.join("background-tasks")) {
            if sibling.is_dir() {
                return Some(sibling);
            }
        }
        #[cfg(windows)]
        if let Some(appdata) = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA")) {
            let path = PathBuf::from(appdata).join("TokenBar/background-tasks");
            if path.is_dir() {
                return Some(path);
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(home) = std::env::var_os("HOME") {
            let path = PathBuf::from(home).join("Library/Application Support/TokenBar/background-tasks");
            if path.is_dir() {
                return Some(path);
            }
        }
        None
    }

    fn read_external_background_tasks(
        &self,
        root: &Path,
        platform: &str,
        now_ms: i64,
    ) -> HashMap<String, (i64, String)> {
        let Some(dir) = self.external_background_tasks_dir(root) else {
            return HashMap::new();
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return HashMap::new();
        };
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
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.len() > 64 * 1024 {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(record) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            if record.get("schema_version").and_then(Value::as_i64) != Some(1)
                || record.get("platform").and_then(Value::as_str) != Some(platform)
            {
                continue;
            }
            let Some(thread_id) = record
                .get("thread_id")
                .and_then(Value::as_str)
                .filter(|id| is_safe_agy_id(id))
            else {
                continue;
            };
            let Some(task_id) = record
                .get("task_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let Some(name) = record
                .get("name")
                .and_then(Value::as_str)
                .and_then(flattened)
            else {
                continue;
            };
            let status = record.get("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(status, "starting" | "running") {
                continue;
            }
            let Some(created_ms) = record
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(parse_timestamp_ms)
            else {
                continue;
            };
            if now_ms - created_ms >= HOLD_LIMIT_MS {
                continue;
            }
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
            grouped
                .entry(thread_id.to_string())
                .or_default()
                .push((started_ms, task_id.to_string(), activity));
        }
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

    fn read_agy_swarm_cached(&mut self, path: &Path) -> Option<(FileStamp, AgySwarmManifest)> {
        let Some(stamp) = file_stamp(path) else {
            self.agy_swarm_cache.remove(path);
            return None;
        };
        if let Some((cached_stamp, cached)) = self.agy_swarm_cache.get(path) {
            if cached_stamp == &stamp {
                return Some((stamp, cached.clone()));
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
        let manifest = AgySwarmManifest { members };
        self.agy_swarm_cache
            .insert(path.to_path_buf(), (stamp.clone(), manifest.clone()));
        Some((stamp, manifest))
    }

    fn read_antigravity_sessions(
        &mut self,
        root: &Path,
        now_ms: i64,
        followed: &mut HashSet<PathBuf>,
    ) -> Option<HashMap<String, AgySession>> {
        let db_path = root.join("conversation_summaries.db");
        if !db_path.is_file() {
            return None;
        }
        let conn = open_sqlite_readonly(&db_path)?;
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

        struct Raw {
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
                Ok(Raw {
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
        let raws: BTreeMap<String, Raw> = rows.flatten().map(|r| (r.id.clone(), r)).collect();

        let annotations = root.join("annotations");
        let mut root_annotations: HashMap<String, (Option<PbtxtAnnotation>, Option<FileStamp>)> = HashMap::new();
        for row in raws.values() {
            if row.parent_id.is_some() || extra_parents.contains_key(&row.id) || row.nesting_depth != 0 {
                continue;
            }
            let pbtxt = annotations.join(format!("{}.pbtxt", row.id));
            let (ann, stamp) = self.read_pbtxt_cached(&pbtxt);
            if let Some(a) = &ann {
                for side_id in &a.side_question_cascade_ids {
                    extra_parents.entry(side_id.clone()).or_insert_with(|| row.id.clone());
                }
            }
            root_annotations.insert(row.id.clone(), (ann, stamp));
        }

        let resolve_root_parent = |start_id: &str| -> Option<String> {
            let mut visited = HashSet::new();
            visited.insert(start_id.to_string());
            let mut current = start_id.to_string();
            for _ in 0..16 {
                let next = raws
                    .get(&current)
                    .and_then(|r| r.parent_id.as_deref())
                    .or_else(|| extra_parents.get(&current).map(String::as_str))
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

        struct SynthesizedSide {
            id: String,
            parent_id: String,
            title: String,
            workspace_path: Option<String>,
            last_modified_ms: Option<i64>,
            last_user_input_ms: Option<i64>,
            last_user_input_step_index: Option<i64>,
            parent_ann: Option<PbtxtAnnotation>,
            parent_ann_stamp: Option<FileStamp>,
            killed: bool,
            active_status: bool,
            not_fully_idle: bool,
        }

        let brain = root.join("brain");
        let mut synthesized_sides: BTreeMap<String, SynthesizedSide> = BTreeMap::new();
        let side_candidates: Vec<String> = extra_parents
            .keys()
            .filter(|id| !raws.contains_key(*id))
            .cloned()
            .collect();
        for side_id in side_candidates {
            let Some(parent_id) = resolve_root_parent(&side_id) else {
                continue;
            };
            let Some(parent_row) = raws.get(&parent_id) else {
                continue;
            };
            if parent_row.parent_id.is_some() || parent_row.nesting_depth != 0 {
                continue;
            }
            let (parent_ann, parent_ann_stamp) = root_annotations
                .get(&parent_id)
                .cloned()
                .unwrap_or((None, None));
            let parent_archived = archived_ids.contains(&parent_id)
                || parent_ann.as_ref().is_some_and(|a| a.archived);
            let side_pbtxt = annotations.join(format!("{side_id}.pbtxt"));
            let (side_ann, _) = self.read_pbtxt_cached(&side_pbtxt);
            let side_archived = archived_ids.contains(&side_id)
                || side_ann.as_ref().is_some_and(|a| a.archived);
            if parent_archived || side_archived {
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
                continue;
            }

            let turn = transcript_stamp.as_ref().map(|stamp| {
                followed.insert(transcript.clone());
                self.agy_turn(&transcript, stamp.len)
            });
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
            let last_modified_ms = turn
                .as_ref()
                .and_then(|t| t.last_ms)
                .or_else(|| transcript_stamp.as_ref().map(|s| s.modified_ms).filter(|&m| m > 0))
                .or(db_mtime_ms);
            let has_pending_model_turn = turn.as_ref().is_some_and(|t| t.has_pending_model_turn);
            let active_status = !is_last_step_cancelled && (is_latest_step_active || has_pending_model_turn);

            synthesized_sides.insert(
                side_id.clone(),
                SynthesizedSide {
                    id: side_id,
                    parent_id,
                    title,
                    workspace_path: parent_row.workspace_path.clone(),
                    last_modified_ms,
                    last_user_input_ms: turn.as_ref().and_then(|t| t.prompt_ms),
                    last_user_input_step_index: turn.as_ref().and_then(|t| t.prompt_step_index),
                    parent_ann,
                    parent_ann_stamp,
                    killed: parent_row.killed,
                    active_status,
                    not_fully_idle: active_status || has_running_steps,
                },
            );
        }

        let ancestors_of = |start_id: &str| -> Vec<String> {
            let mut chain = Vec::new();
            let mut visited = HashSet::new();
            visited.insert(start_id.to_string());
            let mut current = start_id;
            for _ in 0..16 {
                let next = raws
                    .get(current)
                    .and_then(|r| r.parent_id.as_deref())
                    .or_else(|| extra_parents.get(current).map(String::as_str))
                    .filter(|p| !p.is_empty());
                let Some(parent) = next else {
                    break;
                };
                if !visited.insert(parent.to_string()) {
                    break;
                }
                chain.push(parent.to_string());
                if synthesized_sides.contains_key(parent) {
                    break;
                }
                current = chain.last().map(String::as_str).unwrap_or("");
            }
            chain
        };

        let mut swarms: HashMap<String, (FileStamp, AgySwarmManifest)> = HashMap::new();
        for row in raws.values() {
            if row.parent_id.is_some()
                || extra_parents.contains_key(&row.id)
                || row.nesting_depth != 0
                || !(row.step_count > 0 || row.active_status || row.not_fully_idle)
            {
                continue;
            }
            let members_path = brain.join(&row.id).join(".system_generated/swarm/members.json");
            if let Some(swarm) = self.read_agy_swarm_cached(&members_path) {
                swarms.insert(row.id.clone(), swarm);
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

        let mut active_descendant_ids: HashMap<String, HashSet<String>> = HashMap::new();
        let mut active_children: HashMap<String, Vec<ActiveChild>> = HashMap::new();
        let mut delegation_started: HashMap<String, i64> = HashMap::new();

        for row in raws.values() {
            if row.killed || (row.parent_id.is_none() && !extra_parents.contains_key(&row.id)) {
                continue;
            }
            if row.agent_name.as_deref().is_some_and(is_auxiliary_agy_agent) {
                continue;
            }
            if !(row.active_status || row.not_fully_idle) {
                continue;
            }
            let ancestors = ancestors_of(&row.id);
            let Some(root_id) = ancestors.last().cloned() else {
                continue;
            };
            if root_id == row.id {
                continue;
            }
            let intermediate = &ancestors[..ancestors.len() - 1];
            if intermediate.iter().any(|anc_id| {
                raws.get(anc_id).is_some_and(|anc| {
                    anc.killed || anc.agent_name.as_deref().is_some_and(is_auxiliary_agy_agent)
                })
            }) {
                continue;
            }
            if let Some((_, swarm)) = swarms.get(&root_id) {
                let blocked_by_swarm = swarm.members.iter().any(|(name, m)| {
                    (m.conversation_id == row.id || intermediate.contains(&m.conversation_id))
                        && (m.killed || m.role == "coordinator" || is_auxiliary_agy_agent(name))
                });
                if blocked_by_swarm {
                    continue;
                }
            }

            let child_transcript = agy_transcript(&brain, &row.id);
            let child_stamp = file_stamp(&child_transcript);
            let child_latest_ms = row
                .last_modified_ms
                .unwrap_or(0)
                .max(child_stamp.as_ref().map_or(0, |s| s.modified_ms));
            if child_latest_ms > 0 && now_ms - child_latest_ms >= QUIET_LIMIT_MS {
                continue;
            }

            let desc_set = active_descendant_ids.entry(root_id.clone()).or_default();
            desc_set.insert(row.id.clone());
            for anc_id in intermediate {
                desc_set.insert(anc_id.clone());
            }

            let created_ms = is_safe_agy_id(&row.id)
                .then(|| root.join("conversations").join(format!("{}.db", row.id)))
                .and_then(|p| fs::metadata(p).ok())
                .and_then(|m| m.created().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .filter(|&ms| ms > 0);
            if let Some(started) = row.last_user_input_ms.or(created_ms).or(row.last_modified_ms) {
                let entry = delegation_started.entry(root_id.clone()).or_insert(started);
                *entry = (*entry).min(started);
            }

            let child_activity = child_stamp.as_ref().and_then(|stamp| {
                followed.insert(child_transcript.clone());
                self.agy_turn(&child_transcript, stamp.len).activity()
            });
            let direct_parent = ancestors.first().map(String::as_str).unwrap_or(root_id.as_str());
            let meta = is_safe_agy_id(&row.id)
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

            active_children.entry(root_id).or_default().push(ActiveChild {
                id: row.id.clone(),
                ancestors,
                agent_name: row.agent_name.clone(),
                title: row.title.clone(),
                meta,
                activity: child_activity,
            });
        }

        let format_subagent = |child: &ActiveChild| -> String {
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
        };

        let mut sessions = HashMap::new();
        for row in raws.values() {
            if row.parent_id.is_some()
                || extra_parents.contains_key(&row.id)
                || row.nesting_depth != 0
                || !(row.step_count > 0 || row.active_status || row.not_fully_idle)
            {
                continue;
            }
            let (annotation, annotation_stamp) = root_annotations
                .get(&row.id)
                .cloned()
                .unwrap_or_else(|| {
                    let pbtxt = annotations.join(format!("{}.pbtxt", row.id));
                    self.read_pbtxt_cached(&pbtxt)
                });

            let children = active_children.remove(&row.id).unwrap_or_default();
            let desc_ids = active_descendant_ids.remove(&row.id).unwrap_or_default();
            let mut delegation_parts: Vec<String> = Vec::new();
            let has_active_delegation = if let Some((swarm_stamp, swarm)) = swarms.get(&row.id) {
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
                    .max(row.last_modified_ms.unwrap_or(0));
                let swarm_recent =
                    swarm_latest_ms == 0 || now_ms - swarm_latest_ms < QUIET_LIMIT_MS;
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
                for child in &children {
                    let in_swarm = swarm_conv_ids.contains(child.id.as_str())
                        || child
                            .ancestors
                            .iter()
                            .take(child.ancestors.len().saturating_sub(1))
                            .any(|anc| swarm_conv_ids.contains(anc.as_str()));
                    if !in_swarm {
                        has_extra = true;
                        let label = format_subagent(child);
                        if !delegation_parts.contains(&label) {
                            delegation_parts.push(label);
                        }
                    }
                }
                !active_names.is_empty() || has_extra
            } else {
                for child in &children {
                    let label = format_subagent(child);
                    if !delegation_parts.contains(&label) {
                        delegation_parts.push(label);
                    }
                }
                !children.is_empty()
            };

            sessions.insert(
                row.id.clone(),
                AgySession {
                    id: row.id.clone(),
                    parent_conversation_id: None,
                    title: annotation.as_ref().and_then(|a| a.title.clone()).or_else(|| row.title.clone()),
                    preview: row.preview.clone(),
                    workspace_path: row.workspace_path.clone(),
                    last_modified_ms: row.last_modified_ms,
                    last_modified_s: row.last_modified_ms.map_or(0, |m| m.div_euclid(1000)),
                    last_user_input_ms: row.last_user_input_ms,
                    last_user_input_step_index: row.last_user_input_step_index,
                    last_user_view_ms: annotation.as_ref().and_then(|a| a.last_user_view_ms),
                    last_user_view_s: annotation.as_ref().and_then(|a| a.last_user_view_s),
                    annotation_modified_ms: annotation_stamp.map(|s| s.modified_ms),
                    has_annotation: annotation.is_some(),
                    marked_as_unread: annotation.as_ref().is_some_and(|a| a.marked_as_unread),
                    archived: archived_ids.contains(&row.id) || annotation.as_ref().is_some_and(|a| a.archived),
                    killed: row.killed,
                    active_status: row.active_status,
                    not_fully_idle: row.not_fully_idle,
                    has_active_delegation,
                    delegation_activity: (!delegation_parts.is_empty())
                        .then(|| delegation_parts.join(" · ")),
                    delegation_started_ms: delegation_started.get(&row.id).copied(),
                },
            );
        }
        for side in synthesized_sides.into_values() {
            let children = active_children.remove(&side.id).unwrap_or_default();
            let mut delegation_parts: Vec<String> = Vec::new();
            for child in &children {
                let label = format_subagent(child);
                if !delegation_parts.contains(&label) {
                    delegation_parts.push(label);
                }
            }
            let has_active_delegation = !children.is_empty();
            let last_modified_s = side.last_modified_ms.map_or(0, |m| m.div_euclid(1000));
            if !(last_modified_s > 0 || side.active_status || side.not_fully_idle || has_active_delegation) {
                continue;
            }
            sessions.insert(
                side.id.clone(),
                AgySession {
                    id: side.id.clone(),
                    parent_conversation_id: Some(side.parent_id),
                    title: Some(side.title),
                    preview: None,
                    workspace_path: side.workspace_path,
                    last_modified_ms: side.last_modified_ms,
                    last_modified_s,
                    last_user_input_ms: side.last_user_input_ms,
                    last_user_input_step_index: side.last_user_input_step_index,
                    last_user_view_ms: side.parent_ann.as_ref().and_then(|a| a.last_user_view_ms),
                    last_user_view_s: side.parent_ann.as_ref().and_then(|a| a.last_user_view_s),
                    annotation_modified_ms: side.parent_ann_stamp.map(|s| s.modified_ms),
                    has_annotation: side.parent_ann.is_some(),
                    marked_as_unread: false,
                    archived: false,
                    killed: side.killed,
                    active_status: side.active_status,
                    not_fully_idle: side.not_fully_idle,
                    has_active_delegation,
                    delegation_activity: (!delegation_parts.is_empty())
                        .then(|| delegation_parts.join(" · ")),
                    delegation_started_ms: delegation_started.get(&side.id).copied(),
                },
            );
        }
        Some(sessions)
    }

    // -- Codex ---------------------------------------------------------------

    fn collect_codex(&mut self, root: &Path, now_ms: i64) -> Option<(Vec<DesktopUnreadTask>, Vec<DesktopRunningTask>)> {
        if !root.is_dir() {
            return None;
        }
        let legacy_unread_ids = self.read_codex_unread_ids(root);
        let db_path = newest_codex_state_db(root)?;
        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
        let unread_ids = codex_db_unread_ids(&conn).unwrap_or(legacy_unread_ids);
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

        let mut running = Vec::new();
        let mut unread = Vec::new();
        let mut followed = HashSet::new();
        for thread in threads {
            let rollout = thread.rollout_path.as_deref().map(PathBuf::from);
            let stamp = rollout.as_deref().and_then(file_stamp);
            let workspace_label = thread.cwd.as_deref().and_then(workspace_basename).map(str::to_string);
            let title = session_title(thread.title.as_deref(), None, "Codex 会话");
            if let (Some(path), Some(stamp)) = (&rollout, &stamp) {
                followed.insert(path.clone());
                let state = self.codex_turn_state(path, stamp.len);
                let last_activity = stamp.modified_ms.max(state.last_event_ms.unwrap_or(0));
                if state.running && now_ms - last_activity < QUIET_LIMIT_MS {
                    running.push(DesktopRunningTask {
                        id: thread.id.clone(),
                        platform: "codex".into(),
                        title,
                        workspace_path: thread.cwd.clone(),
                        workspace_label,
                        started_at_ms: state.started_at_ms.unwrap_or(thread.updated_at_ms),
                        current_step: state.activity.clone(),
                        is_background: false,
                        blocks_completion: true,
                    });
                    continue;
                }
            }
            if !unread_ids.contains(&thread.id) {
                continue;
            }
            let preview = match (&rollout, &stamp) {
                (Some(path), Some(stamp)) => self.codex_preview(path, stamp),
                _ => CodexPreview::default(),
            };
            unread.push(DesktopUnreadTask {
                id: thread.id.clone(),
                platform: "codex".into(),
                title,
                workspace_path: thread.cwd.clone(),
                workspace_label,
                completed_at_ms: thread.updated_at_ms,
                turn_duration_ms: preview.duration_ms,
                last_user_prompt: preview.prompt,
                last_reply_preview: preview.reply,
                parent_id: None,
            });
        }
        self.codex_turns.retain(|path, _| followed.contains(path));
        self.codex_previews.retain(|path, _| followed.contains(path));
        Some((unread, running))
    }

    fn read_codex_unread_ids(&mut self, root: &Path) -> HashSet<String> {
        let identity = self.codex_identity(root);
        let path = root.join(".codex-global-state.json");
        let Some(stamp) = file_stamp(&path) else {
            return HashSet::new();
        };
        if let Some((cached_path, cached_stamp, ids)) = &self.codex_unread_cache {
            if cached_path == &path && cached_stamp == &stamp {
                return ids.clone();
            }
        }
        let parsed = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if let Some(json) = &parsed {
            self.codex_activity_ms = codex_activity_times(json);
        }
        let ids = parsed
            .map(|json| codex_unread_ids(&json, identity.as_deref()))
            .unwrap_or_default();
        self.codex_unread_cache = Some((path, stamp, ids.clone()));
        ids
    }

    fn codex_identity(&mut self, root: &Path) -> Option<String> {
        let path = root.join("auth.json");
        let stamp = file_stamp(&path);
        if let Some((cached_path, cached_stamp, identity)) = &self.codex_identity_cache {
            if cached_path == &path && cached_stamp == &stamp {
                return identity.clone();
            }
        }
        let identity = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|json| codex_identity_key(&json));
        self.codex_identity_cache = Some((path, stamp, identity.clone()));
        identity
    }

    /// Follows `task_started` / `task_complete` / `turn_aborted` and commentary notes
    /// (port of `CodexTurnStateReader`).
    fn codex_turn_state(&mut self, path: &Path, len: u64) -> CodexTurnState {
        if let Some(known) = self.codex_turns.get(path) {
            if known.offset == len {
                return known.state.clone();
            }
            if known.offset < len {
                let next = advance_lines(path, known.offset, len, known.clone(), |progress, line| {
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
                self.codex_turns.insert(path.to_path_buf(), next.clone());
                return next.state;
            }
        }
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
        let progress = CodexTurnProgress { offset, state };
        self.codex_turns.insert(path.to_path_buf(), progress.clone());
        progress.state
    }

    fn codex_preview(&mut self, path: &Path, stamp: &FileStamp) -> CodexPreview {
        if let Some((cached, preview)) = self.codex_previews.get(path) {
            if cached == stamp {
                return preview.clone();
            }
        }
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
        self.codex_previews.insert(path.to_path_buf(), (stamp.clone(), preview.clone()));
        preview
    }

    // -- caches --------------------------------------------------------------

    fn read_pbtxt_cached(&mut self, path: &Path) -> (Option<PbtxtAnnotation>, Option<FileStamp>) {
        let Some(stamp) = file_stamp(path) else {
            self.pbtxt_cache.remove(path);
            return (None, None);
        };
        if let Some((cached_stamp, cached)) = self.pbtxt_cache.get(path) {
            if cached_stamp == &stamp {
                return (Some(cached.clone()), Some(stamp));
            }
        }
        if stamp.len > 256 * 1024 {
            return (None, None);
        }
        let Ok(text) = fs::read_to_string(path) else {
            return (None, None);
        };
        let parsed = parse_pbtxt_annotation(&text);
        self.pbtxt_cache.insert(path.to_path_buf(), (stamp.clone(), parsed.clone()));
        (Some(parsed), Some(stamp))
    }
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

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    let duration = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    let modified_ms = duration.map(|d| d.as_millis() as i64).unwrap_or(0);
    let modified_ns = duration.map(|d| d.subsec_nanos()).unwrap_or(0);
    Some(FileStamp {
        modified_ms,
        modified_ns,
        len: meta.len(),
    })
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
        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.set_app_state("antigravity", true, Some(1_794_480_000_000));
        let snap = monitor.poll(&codex_dir, &dir, now_ms);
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
        let snap_side = monitor.poll(&codex_dir, &dir, now_ms + 5_000);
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
        let snap_swarm = monitor.poll(&codex_dir, &dir, now_ms + 10_000);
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
        let snap_done = monitor.poll(&codex_dir, &dir, now_ms + 25_000);
        assert!(snap_done.running.is_empty());
        assert!(snap_done.background.is_empty());
        assert_eq!(snap_done.unread.len(), 1);
        assert_eq!(snap_done.unread[0].id, "root-1");

        monitor.mark_opened("antigravity", "root-1", now_ms + 26_000);
        let snap_opened = monitor.poll(&codex_dir, &dir, now_ms + 27_000);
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
        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.set_app_state("antigravity", true, Some(1_794_480_000_000));

        // At ~2m 38s (< 5 min): non-daemon steps (12, 13, 14) still block `unread` ("done"),
        // keeping the session in `background`.
        let snap = monitor.poll(&codex_dir, &dir, now_ms);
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
        let snap_timeout = monitor.poll(&codex_dir, &dir, 1_794_486_594_000 + AGY_BG_COMPLETION_HOLD_MS);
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
        let snap_daemon = monitor.poll(&codex_dir, &dir, late_ms + 1_000);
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
        let snap_prev_turn = monitor.poll(&codex_dir, &dir, 1_794_512_491_000);
        assert_eq!(
            snap_prev_turn.unread.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["root-bg"]
        );

        // Final background steps finish (`status = 3`) -> once opened/read, `background` is also empty.
        conv_db
            .execute("UPDATE steps SET status = 3 WHERE idx IN (11, 18)", [])
            .unwrap();
        monitor.mark_opened("antigravity", "root-bg", 1_794_512_500_000);
        let snap_cleared = monitor.poll(&codex_dir, &dir, 1_794_512_501_000);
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

    #[test]
    fn antigravity_assistant_session_never_enters_unread_or_recent() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-agy-assistant-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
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
        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.set_app_state("antigravity", true, Some(1_796_000_000_000));

        // While running, `agy-assistant` sits in the pinned `assistant` slot (live) rather than
        // duplicating in `running`, `worker-1` shows in `running`, and `bg-1` shows in `assistant_tasks`.
        let t0 = 1_796_007_300_000;
        let snap_running = monitor.poll(&codex_dir, &dir, t0);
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
        let snap_finished = monitor.poll(&codex_dir, &dir, t0 + 20_000);
        assert_eq!(snap_finished.assistant.as_ref().map(|a| (a.id.as_str(), a.is_running)), Some(("agy-assistant", false)));
        assert!(snap_finished.background.is_empty());
        assert_eq!(snap_finished.unread.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["worker-1"]);
        assert_eq!(snap_finished.assistant_tasks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["bg-1"]);
        assert!(snap_finished.recent.is_empty());

        let snap_after_grace = monitor.poll(&codex_dir, &dir, t0 + 25_000);
        assert_eq!(snap_after_grace.unread.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["worker-1"]);
        assert_eq!(snap_after_grace.assistant_tasks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["bg-1"]);
        assert!(snap_after_grace.recent.is_empty());

        // Once the assistant-managed task finishes, `assistant_tasks` clears automatically.
        fs::write(
            dir.join("assistant/state.json"),
            r#"{"schemaVersion":1,"assistant":{"enabled":true,"provider":"antigravity","sessionId":"agy-assistant"},"backgroundTasks":{"bg-1":{"taskId":"bg-1","provider":"antigravity","originSessionId":"worker-1","name":"蓝盾构建等待","status":"succeeded","startedAt":"2026-11-30T02:54:00Z"}}}"#,
        )
        .unwrap();
        let snap_bg_done = monitor.poll(&codex_dir, &dir, t0 + 28_000);
        assert!(snap_bg_done.assistant_tasks.is_empty());
        assert_eq!(snap_bg_done.unread.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["worker-1"]);

        // Deactivating assistant clears the pinned slot without retroactively surfacing past assistant turns as unread.
        fs::write(
            dir.join("assistant/state.json"),
            r#"{"schemaVersion":1,"assistant":{"enabled":false,"provider":"antigravity","sessionId":"agy-assistant"}}"#,
        )
        .unwrap();
        let snap_deactivated = monitor.poll(&codex_dir, &dir, t0 + 30_000);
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
        monitor.set_app_state("antigravity", true, Some(now_ms - 3_600_000));
        // While Antigravity is in front showing `heavy-active`, skip without consuming dedup slot.
        monitor.record_foreground(Some("antigravity"), now_ms - 1_000);
        let _ = monitor.poll(&codex_dir, &dir, now_ms);
        assert!(monitor.poll_agy_cache_expiry_with_window(&dir, now_ms, true).is_empty());

        // Switching away from Antigravity allows `heavy-active` to alert once; `one-off` stays skipped.
        monitor.record_foreground(None, now_ms + 1_000);
        let _ = monitor.poll(&codex_dir, &dir, now_ms + 1_000);
        let alerts = monitor.poll_agy_cache_expiry_with_window(&dir, now_ms + 1_000, true);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].id, "heavy-active");
        assert_eq!(alerts[0].prompt_tokens, 170_000);
        assert_eq!(alerts[0].idle_minutes, 48);
        assert!(alerts[0].reasons.contains(&"multi_turn_active".to_string()));

        monitor.mark_agy_cache_expiry_notified(&alerts[0].id, alerts[0].last_turn_ms, true, now_ms + 1_000);
        let mut reloaded = DesktopTaskMonitor::new(Some(state_file));
        reloaded.set_app_state("antigravity", true, Some(now_ms - 3_600_000));
        reloaded.record_foreground(None, now_ms + 65_000);
        let _ = reloaded.poll(&codex_dir, &dir, now_ms + 65_000);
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
        let mut monitor = DesktopTaskMonitor::new(None);
        monitor.set_app_state("antigravity", true, Some((base_s - 600) * 1_000));
        monitor.record_foreground(None, now_ms - 10_000);

        let snap_run = monitor.poll(&codex_dir, &dir, now_ms);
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

        let snap_done = monitor.poll(&codex_dir, &dir, now_ms + 5_000);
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
        let snap_opened = monitor.poll(&codex_dir, &dir, now_ms + 7_000);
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
        let snap_delegated = monitor.poll(&codex_dir, &dir, (turn2_s - 2) * 1_000);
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
        let snap_turn2 = monitor.poll(&codex_dir, &dir, (turn2_s + 10) * 1_000);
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
        let snap_cleared = monitor.poll(&codex_dir, &dir, (view_after_s + 5) * 1_000);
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
}
