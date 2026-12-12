//! Versioned, compact binary incremental cache for local snapshot parsing.
//!
//! Stores per-file parsed raw outputs keyed by canonical/exact path and file
//! metadata stamps (`len`, `mtime_secs`, `mtime_nanos`, plus `-wal`/`-shm`
//! stamps for SQLite databases). Merging always reapplies live summaries,
//! pricing catalogs, and account ledgers so results stay 100% exact.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use chrono::{Datelike, NaiveDate};

use crate::usage::{
    BillingBasis, CacheWriteBreakdown, CostSource, ServiceTier, StatisticsTimeZone,
    TokenCostBreakdown, UnifiedMessage,
};
use crate::{
    ActivityCostSource, ActivityServiceTier, ContextOccupancy, GenerationMetrics, RequestSummary,
    SessionSummary, TokenBreakdown as ActivityTokenBreakdown, SCHEMA_VERSION,
};

const CACHE_MAGIC: &[u8; 8] = b"TBARC007";
const CACHE_FORMAT_VERSION: u32 = 7;
const CACHE_HEADER_BYTES: usize = 40;
const MAX_CACHE_FILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_COLLECTION_LEN: usize = 2_000_000;
const MAX_STRING_BYTES: usize = 4 * 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
}

impl FileStamp {
    pub fn from_metadata(meta: &fs::Metadata) -> Option<Self> {
        let modified = meta.modified().ok()?;
        let (mtime_secs, mtime_nanos) = match modified.duration_since(UNIX_EPOCH) {
            Ok(dur) => (i64::try_from(dur.as_secs()).ok()?, dur.subsec_nanos()),
            Err(err) => {
                let dur = err.duration();
                let secs = i64::try_from(dur.as_secs()).ok()?;
                (-secs, dur.subsec_nanos())
            }
        };
        Some(Self {
            len: meta.len(),
            mtime_secs,
            mtime_nanos,
        })
    }

    pub fn from_path(path: &Path) -> Option<Self> {
        #[cfg(windows)]
        {
            if let Some(stamp) = file_stamp_windows_fast(path) {
                return Some(stamp);
            }
        }
        fs::metadata(path)
            .ok()
            .and_then(|meta| Self::from_metadata(&meta))
    }

    pub fn local_date(self) -> Option<NaiveDate> {
        let ms = self
            .mtime_secs
            .checked_mul(1_000)?
            .checked_add(i64::from(self.mtime_nanos / 1_000_000))?;
        crate::usage::StatisticsTimeZone::Local.date_at_ms(ms)
    }
}

/// Content-bearing SQLite file stamp (`db` + optional non-empty `-wal` + WAL
/// commit fingerprint).
///
/// Deliberately excludes `-shm` mtime and zero-byte `-wal` files: on Windows,
/// SQLite updates `-shm` mtime and may create/touch a 0-byte `-wal` even on
/// read-only opens, which would cause self-invalidating cache misses. When a
/// non-empty `-wal` is present, `wal_salt` stores a content fingerprint built
/// from the `.db` `file_change_counter` (`24..28`) and the `-shm`
/// `WalIndexHdr` (`0..48`, verified against `48..96`; untouched by read-only
/// opens, updated on every WAL commit including mid-WAL frame reuse), falling
/// back to `-wal` head+tail bytes when `-shm` is absent or mid-update.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SqliteStamp {
    pub db: FileStamp,
    pub wal: Option<FileStamp>,
    pub wal_salt: u64,
}

impl SqliteStamp {
    pub fn from_path(path: &Path) -> Option<Self> {
        let db = FileStamp::from_path(path)?;
        let wal_path = append_path_suffix(path, "-wal");
        let wal = FileStamp::from_path(&wal_path).filter(|stamp| stamp.len > 0);
        let wal_salt = wal
            .map(|s| compute_wal_fingerprint(path, &wal_path, s.len))
            .unwrap_or(0);
        Some(Self { db, wal, wal_salt })
    }

    pub fn newest_local_date(self) -> Option<NaiveDate> {
        [Some(self.db), self.wal]
            .into_iter()
            .flatten()
            .filter_map(FileStamp::local_date)
            .max()
    }
}

/// Computes a 64-bit content fingerprint for a WAL-active SQLite database.
///
/// Prefers the consistent `-shm` `WalIndexHdr` (`0..48 == 48..96`,
/// `isInit != 0`), which captures `iChange`, `mxFrame`, `aFrameCksum`, `aSalt`,
/// and `aCksum` without being mutated by read-only SQLite opens (which only
/// touch lock bytes `96..128`). Also mixes in the `.db` header's
/// `file_change_counter` (`24..28`). Falls back to hashing `-wal` header
/// (`0..32`) plus tail (up to 4096 bytes) when `-shm` is absent or torn.
pub fn compute_wal_fingerprint(db_path: &Path, wal_path: &Path, wal_len: u64) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x100000001b3);
        }
        *h ^= 0xff;
    };

    if let Ok(mut db_file) = File::open(db_path) {
        let mut db_hdr = [0u8; 28];
        if db_file.read_exact(&mut db_hdr).is_ok() {
            mix(&mut h, &db_hdr[24..28]);
        }
    }

    let shm_path = append_path_suffix(db_path, "-shm");
    if let Ok(mut shm_file) = File::open(&shm_path) {
        let mut shm_hdr = [0u8; 96];
        if shm_file.read_exact(&mut shm_hdr).is_ok()
            && shm_hdr[12] != 0
            && shm_hdr[0..48] == shm_hdr[48..96]
        {
            mix(&mut h, b"shm");
            mix(&mut h, &shm_hdr[0..48]);
            return h;
        }
    }

    mix(&mut h, b"wal");
    if let Ok(mut wal_file) = File::open(wal_path) {
        let head_len = wal_len.min(32) as usize;
        let mut head = [0u8; 32];
        if head_len > 0 && wal_file.read_exact(&mut head[..head_len]).is_ok() {
            mix(&mut h, &head[..head_len]);
        }
        if wal_len > head_len as u64 {
            let tail_start = wal_len.saturating_sub(4096).max(head_len as u64);
            let tail_len = (wal_len - tail_start) as usize;
            if tail_len > 0 && wal_file.seek(SeekFrom::Start(tail_start)).is_ok() {
                let mut tail = vec![0u8; tail_len];
                if wal_file.read_exact(&mut tail).is_ok() {
                    mix(&mut h, &tail);
                }
            }
        }
    }
    h
}

pub fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Fast Windows metadata query via `GetFileAttributesExW` (NTFS `FastIoQueryOpen`).
///
/// Unlike `std::fs::metadata`, which opens a handle via `CreateFileW` (triggering
/// minifilter/Defender scans across hundreds of `-wal` sidecars),
/// `GetFileAttributesExW` queries the live FCB directly without opening a handle
/// while still avoiding stale `FindNextFileW` directory-entry caches. Falls back
/// to `fs::metadata` for reparse points, directories, long paths, or pre-1970 times.
#[cfg(windows)]
fn file_stamp_windows_fast(path: &Path) -> Option<FileStamp> {
    use std::os::windows::ffi::OsStrExt;

    #[repr(C)]
    #[derive(Default)]
    struct Win32FileAttributeData {
        dw_file_attributes: u32,
        ft_creation_time_low: u32,
        ft_creation_time_high: u32,
        ft_last_access_time_low: u32,
        ft_last_access_time_high: u32,
        ft_last_write_time_low: u32,
        ft_last_write_time_high: u32,
        n_file_size_high: u32,
        n_file_size_low: u32,
    }

    const GET_FILE_EX_INFO_STANDARD: i32 = 0;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;

    use std::ffi::c_void;
    use std::sync::OnceLock;

    type GetFileAttributesExFn = unsafe extern "system" fn(
        *const u16,
        i32,
        *mut Win32FileAttributeData,
    ) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleA(lp_module_name: *const u8) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    }

    static GET_FILE_ATTRIBUTES_EX_W: OnceLock<Option<GetFileAttributesExFn>> = OnceLock::new();
    let get_attrs = (*GET_FILE_ATTRIBUTES_EX_W.get_or_init(|| unsafe {
        let module = GetModuleHandleA(b"kernel32.dll\0".as_ptr());
        if module.is_null() {
            return None;
        }
        let proc = GetProcAddress(module, b"GetFileAttributesExW\0".as_ptr());
        if proc.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*const c_void, GetFileAttributesExFn>(
            proc,
        ))
    }))?;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    if wide.len() >= 248 {
        return None;
    }
    let mut data = Win32FileAttributeData::default();
    // SAFETY: `wide` is NUL-terminated UTF-16, `data` matches Win32
    // `WIN32_FILE_ATTRIBUTE_DATA`, and `get_attrs` is `kernel32!GetFileAttributesExW`.
    let ok = unsafe { get_attrs(wide.as_ptr(), GET_FILE_EX_INFO_STANDARD, &mut data) };
    if ok == 0 {
        return None;
    }
    if (data.dw_file_attributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0 {
        return None;
    }
    let ft = ((data.ft_last_write_time_high as u64) << 32) | (data.ft_last_write_time_low as u64);
    let since_unix = ft.checked_sub(WINDOWS_TO_UNIX_EPOCH_100NS)?;
    let mtime_secs = i64::try_from(since_unix / 10_000_000).ok()?;
    let mtime_nanos = ((since_unix % 10_000_000) * 100) as u32;
    let len = ((data.n_file_size_high as u64) << 32) | (data.n_file_size_low as u64);
    Some(FileStamp {
        len,
        mtime_secs,
        mtime_nanos,
    })
}

#[derive(Debug, Clone, Default)]
pub struct CachedAgySummaryRecord {
    pub title: Option<String>,
    pub parent_conversation_id: Option<String>,
    pub agent_name: Option<String>,
    pub workspace_key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CachedAgyConversation {
    pub stamp: SqliteStamp,
    pub db_workspace_key: Option<String>,
    pub messages: Vec<UnifiedMessage>,
}

#[derive(Debug, Clone)]
pub struct CachedAgySummaries {
    pub path: String,
    pub stamp: SqliteStamp,
    pub records: HashMap<String, CachedAgySummaryRecord>,
}

#[derive(Debug, Clone)]
pub struct CachedAgyHubTitles {
    pub path: String,
    pub stamp: FileStamp,
    pub titles: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct CachedAnnotationTitle {
    pub stamp: FileStamp,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedServiceTierSnapshot {
    pub timestamp_ms: i64,
    pub tier: ServiceTier,
}

#[derive(Debug, Clone)]
pub struct CachedCodexIdentity {
    pub physical_id: String,
    pub upstream_id: String,
    pub subagent_parent_id: Option<String>,
    pub started_at_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct CachedCodexFile {
    pub stamp: FileStamp,
    pub messages: Vec<UnifiedMessage>,
    pub service_tier_snapshots: Vec<CachedServiceTierSnapshot>,
    pub identity: Option<CachedCodexIdentity>,
}

#[derive(Debug, Clone)]
pub struct CachedCodexTitleIndex {
    pub path: String,
    pub stamp: FileStamp,
    pub titles: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct CachedClaudeFile {
    pub stamp: FileStamp,
    pub messages: Vec<UnifiedMessage>,
    pub custom_title: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CachedClaudeDesktopRecord {
    pub stamp: FileStamp,
    pub is_local_session: bool,
    pub cli_session_id: Option<String>,
    pub effort: Option<String>,
    pub title: Option<String>,
    pub prior_cli_session_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CachedGrokFile {
    pub updates_stamp: FileStamp,
    pub summary_stamp: Option<FileStamp>,
    pub signals_stamp: Option<FileStamp>,
    pub messages: Vec<UnifiedMessage>,
    pub title: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CachedTitledFile {
    pub stamp: FileStamp,
    pub messages: Vec<UnifiedMessage>,
    pub title: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CachedWithDb {
    pub path: String,
    pub stamp: SqliteStamp,
    pub messages: Vec<UnifiedMessage>,
}

#[derive(Debug, Clone)]
pub struct CachedOpenCodeDb {
    pub path: String,
    pub stamp: SqliteStamp,
    pub messages: Vec<UnifiedMessage>,
    pub titles: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct CompactLedgerEntry {
    pub key: String,
    pub account_idx: u32,
    pub last_seen_ms: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct CompactLedger {
    pub version: u32,
    pub account_ids: Vec<String>,
    /// Strictly sorted by `key` in ascending byte order with unique keys.
    pub entries: Vec<CompactLedgerEntry>,
    /// Orphan `last_seen_ms` entries present in the loaded JSON without a
    /// matching `messages` key (non-zero only immediately after raw JSON load).
    pub orphan_last_seen_count: usize,
}

impl CompactLedger {
    pub fn intern_account(&mut self, account_id: &str) -> u32 {
        if let Some(pos) = self.account_ids.iter().position(|id| id == account_id) {
            return pos as u32;
        }
        let idx = self.account_ids.len() as u32;
        self.account_ids.push(account_id.to_string());
        idx
    }

    pub fn from_ledger(ledger: &crate::AntigravityMessageLedger) -> Self {
        let mut compact = Self {
            version: ledger.version,
            account_ids: Vec::new(),
            entries: Vec::with_capacity(ledger.messages.len()),
            orphan_last_seen_count: 0,
        };
        let mut matched_seen = 0usize;
        for (key, account_id) in &ledger.messages {
            let account_idx = compact.intern_account(account_id);
            let last_seen_ms = ledger.last_seen_ms.get(key).copied();
            if last_seen_ms.is_some() {
                matched_seen += 1;
            }
            compact.entries.push(CompactLedgerEntry {
                key: key.clone(),
                account_idx,
                last_seen_ms,
            });
        }
        compact.orphan_last_seen_count = ledger.last_seen_ms.len().saturating_sub(matched_seen);
        compact
    }
}

#[derive(Debug, Clone)]
pub struct CachedLedgerFile {
    pub path: String,
    pub stamp: FileStamp,
    pub ledger: CompactLedger,
}

#[derive(Debug, Default)]
pub struct AntigravityCache {
    pub conversations: HashMap<String, CachedAgyConversation>,
    pub summaries: Option<CachedAgySummaries>,
    pub hub_titles: Option<CachedAgyHubTitles>,
    pub annotations: HashMap<String, CachedAnnotationTitle>,
}

#[derive(Debug, Default)]
pub struct CodexCache {
    pub files: HashMap<String, CachedCodexFile>,
    pub title_index: Option<CachedCodexTitleIndex>,
}

#[derive(Debug, Default)]
pub struct ClaudeCache {
    pub files: HashMap<String, CachedClaudeFile>,
    pub desktop_files: HashMap<String, CachedClaudeDesktopRecord>,
}

/// Environment & configuration signature guarding pre-aggregated Antigravity
/// historical summaries. Any change to window dates, timezone, weekly resets,
/// pricing inputs, or Antigravity account profiles invalidates compiled roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledEnvKey {
    pub days: usize,
    pub today: NaiveDate,
    pub tz: StatisticsTimeZone,
    pub codex_weekly_reset_ms: Option<i64>,
    pub claude_weekly_reset_ms: Option<i64>,
    pub grok_weekly_reset_ms: Option<i64>,
    pub antigravity_weekly_reset_ms: Option<i64>,
    pub pricing_sig: u64,
    pub profiles_sig: u64,
    pub openrouter_windows_sig: u64,
}

#[derive(Debug, Clone)]
pub struct CompiledModelAgg {
    pub provider: String,
    pub model: String,
    pub tokens: ActivityTokenBreakdown,
    pub cost_usd: f64,
    pub turn_count: usize,
}

#[derive(Debug, Clone)]
pub struct CompiledDayAgg {
    pub date: NaiveDate,
    pub tokens: ActivityTokenBreakdown,
    pub cost_usd: f64,
    pub token_costs_complete: Option<TokenCostBreakdown>,
    pub saw_request: bool,
    pub generated_tokens: i64,
    pub model_duration_ms: i64,
    pub first_token_total_ms: f64,
    pub first_token_sample_count: usize,
    pub turn_count: usize,
    pub models: Vec<CompiledModelAgg>,
}

#[derive(Debug, Clone, Default)]
pub struct CompiledTotalsAgg {
    pub tokens: ActivityTokenBreakdown,
    pub cost_usd: f64,
    pub token_costs_complete: Option<TokenCostBreakdown>,
    pub saw_request: bool,
    pub generated_tokens: i64,
    pub model_duration_ms: i64,
    pub first_token_total_ms: f64,
    pub first_token_sample_count: usize,
    pub turn_count: usize,
    pub has_session: bool,
}

#[derive(Debug, Clone)]
pub struct CompiledAccountSlice {
    pub account_id: String,
    pub days: Vec<CompiledDayAgg>,
    pub range_totals: CompiledTotalsAgg,
    pub today_totals: Option<CompiledTotalsAgg>,
    pub account_weekly: Option<CompiledTotalsAgg>,
}

/// Pre-aggregated summary for one Antigravity logical root session (historical
/// or today, single-account or multi-account). Additive across independent root
/// sessions and guarded by exact member `.db` stamps, lineage hash, and ledger
/// touch boundaries.
#[derive(Debug, Clone)]
pub struct CompiledAgyRoot {
    pub root_id: String,
    pub member_stamps: Vec<(String, SqliteStamp)>,
    pub lineage_sig: u64,
    pub max_timestamp_ms: i64,
    pub min_ledger_last_seen_ms: Option<i64>,
    pub single_account_id: Option<String>,
    pub unpriced_models: Vec<String>,
    pub days: Vec<CompiledDayAgg>,
    pub range_totals: CompiledTotalsAgg,
    pub today_totals: Option<CompiledTotalsAgg>,
    pub today_session: Option<SessionSummary>,
    pub codex_top_weekly: Option<CompiledTotalsAgg>,
    pub platform_weekly: Option<CompiledTotalsAgg>,
    pub account_weekly: Option<CompiledTotalsAgg>,
    pub account_slices: Vec<CompiledAccountSlice>,
}

/// Compact hot mirror for a dynamic (e.g. today) Antigravity message's ledger
/// assignment so zero-new-message refreshes avoid loading the full ledger.
#[derive(Debug, Clone)]
pub struct HotLedgerEntry {
    pub key: String,
    pub account_id: String,
    pub last_seen_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct CompiledAgyCache {
    pub env_key: CompiledEnvKey,
    pub ledger_path: Option<String>,
    pub ledger_stamp: Option<FileStamp>,
    /// Earliest timestamp at which any unseen ledger entry could expire.
    /// `None` means there are no unseen ledger entries with expiry risk.
    pub next_ledger_expiry_check_ms: Option<i64>,
    /// Account IDs used by static compiled roots (for `extra_used` specs).
    pub static_used_account_ids: Vec<String>,
    /// Databases that parsed with zero messages (avoids re-opening or loading
    /// cold data on warm refreshes).
    pub empty_dbs: Vec<(String, SqliteStamp)>,
    /// Sorted by `root_id` in ascending order. Wrapped in `Arc` so warm
    /// refreshes reuse compiled roots with zero deep cloning.
    pub roots: Vec<Arc<CompiledAgyRoot>>,
    /// Sorted by `key` in ascending order; covers active/dynamic messages.
    pub hot_ledger: Vec<HotLedgerEntry>,
}

impl CompiledAgyCache {
    /// Returns `.db` paths eligible to live in the lazily loaded Cold section.
    /// Today's sessions and actively WAL-backed databases stay in the Hot
    /// section so active-chat refreshes update only the tiny Hot section
    /// without re-encoding the Cold section.
    pub fn cold_db_paths(&self) -> HashSet<&str> {
        let mut set = HashSet::with_capacity(self.roots.len() * 2 + self.empty_dbs.len());
        for root in &self.roots {
            if root.today_totals.is_some()
                || root.member_stamps.iter().any(|(_, s)| s.wal.is_some())
            {
                continue;
            }
            for (path, _) in &root.member_stamps {
                set.insert(path.as_str());
            }
        }
        for (path, stamp) in &self.empty_dbs {
            if stamp.wal.is_none() {
                set.insert(path.as_str());
            }
        }
        set
    }
}

#[derive(Debug, Clone)]
struct LazyCacheBacking {
    path: PathBuf,
    stamp: FileStamp,
    ledger_offset: u64,
    ledger_len: u64,
    cold_offset: u64,
    cold_len: u64,
}

#[derive(Debug)]
pub struct SnapshotCache {
    pub antigravity: AntigravityCache,
    pub codex: CodexCache,
    pub claude: ClaudeCache,
    pub grok_files: HashMap<String, CachedGrokFile>,
    pub pi_files: HashMap<String, CachedTitledFile>,
    pub workbuddy_files: HashMap<String, CachedTitledFile>,
    pub with_db: Option<CachedWithDb>,
    pub opencode_db: Option<CachedOpenCodeDb>,
    pub agy_ledger: Option<CachedLedgerFile>,
    pub compiled_agy: Option<CompiledAgyCache>,
    pub dirty: bool,
    pub ledger_dirty: bool,
    pub cold_dirty: bool,
    backing: Option<LazyCacheBacking>,
    ledger_loaded: bool,
    cold_loaded: bool,
}

impl Default for SnapshotCache {
    fn default() -> Self {
        Self {
            antigravity: AntigravityCache::default(),
            codex: CodexCache::default(),
            claude: ClaudeCache::default(),
            grok_files: HashMap::new(),
            pi_files: HashMap::new(),
            workbuddy_files: HashMap::new(),
            with_db: None,
            opencode_db: None,
            agy_ledger: None,
            compiled_agy: None,
            dirty: false,
            ledger_dirty: false,
            cold_dirty: false,
            backing: None,
            ledger_loaded: true,
            cold_loaded: true,
        }
    }
}

pub fn default_cache_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("TOKENBAR_SNAPSHOT_CACHE").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(path));
    }
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("LOCALAPPDATA").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(path).join("TokenBar").join("snapshot-cache-v1.bin"));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)?;
    #[cfg(target_os = "macos")]
    {
        Some(home.join("Library/Application Support/TokenBar/snapshot-cache-v1.bin"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(
            std::env::var_os("XDG_CACHE_HOME")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".cache"))
                .join("tokenbar/snapshot-cache-v1.bin"),
        )
    }
}

impl SnapshotCache {
    /// Loads only the compact Hot section (~200-350 KB) of the three-section
    /// cache file. The Ledger and Cold historical conversation sections remain
    /// unloaded on disk until `ensure_ledger_loaded()` / `ensure_cold_loaded()`
    /// is called.
    pub fn load_from_path(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() < CACHE_HEADER_BYTES as u64 || meta.len() > MAX_CACHE_FILE_BYTES {
            return None;
        }
        let stamp = FileStamp::from_metadata(&meta)?;
        let mut file = File::open(path).ok()?;
        let mut header = [0u8; CACHE_HEADER_BYTES];
        file.read_exact(&mut header).ok()?;
        if &header[0..8] != CACHE_MAGIC {
            return None;
        }
        let format_version = u32::from_le_bytes(header[8..12].try_into().ok()?);
        let schema_version = u32::from_le_bytes(header[12..16].try_into().ok()?);
        if format_version != CACHE_FORMAT_VERSION || schema_version != SCHEMA_VERSION {
            return None;
        }
        let hot_len = u64::from_le_bytes(header[16..24].try_into().ok()?);
        let ledger_len = u64::from_le_bytes(header[24..32].try_into().ok()?);
        let cold_len = u64::from_le_bytes(header[32..40].try_into().ok()?);
        let total = (CACHE_HEADER_BYTES as u64)
            .checked_add(hot_len)?
            .checked_add(ledger_len)?
            .checked_add(cold_len)?;
        if total != meta.len() {
            return None;
        }
        let hot_len_usize = usize::try_from(hot_len).ok()?;
        let mut hot_bytes = vec![0u8; hot_len_usize];
        file.read_exact(&mut hot_bytes).ok()?;
        let mut cache = Self::decode_hot(&hot_bytes)?;
        let ledger_offset = CACHE_HEADER_BYTES as u64 + hot_len;
        let cold_offset = ledger_offset + ledger_len;
        cache.backing = Some(LazyCacheBacking {
            path: path.to_path_buf(),
            stamp,
            ledger_offset,
            ledger_len,
            cold_offset,
            cold_len,
        });
        cache.ledger_loaded = ledger_len == 0;
        cache.cold_loaded = cold_len == 0;
        cache.dirty = false;
        cache.ledger_dirty = false;
        cache.cold_dirty = false;
        Some(cache)
    }

    pub fn ensure_ledger_loaded(&mut self) -> bool {
        if self.ledger_loaded {
            return true;
        }
        let Some(ref backing) = self.backing else {
            self.ledger_loaded = true;
            return true;
        };
        if backing.ledger_len == 0 {
            self.ledger_loaded = true;
            return true;
        }
        if backing.ledger_len > MAX_CACHE_FILE_BYTES {
            return false;
        }
        let Some(bytes) = read_backing_slice(backing, backing.ledger_offset, backing.ledger_len)
        else {
            return false;
        };
        let Some(ledger) = decode_ledger_section(&bytes) else {
            return false;
        };
        self.agy_ledger = ledger;
        self.ledger_loaded = true;
        true
    }

    pub fn ensure_cold_loaded(&mut self) -> bool {
        if self.cold_loaded {
            return true;
        }
        let Some(ref backing) = self.backing else {
            self.cold_loaded = true;
            return true;
        };
        if backing.cold_len == 0 {
            self.cold_loaded = true;
            return true;
        }
        if backing.cold_len > MAX_CACHE_FILE_BYTES {
            return false;
        }
        let Some(bytes) = read_backing_slice(backing, backing.cold_offset, backing.cold_len) else {
            return false;
        };
        let Some(cold_convs) = decode_cold_section(&bytes) else {
            return false;
        };
        self.antigravity.conversations.reserve(cold_convs.len());
        for (path, conv) in cold_convs {
            self.antigravity.conversations.entry(path).or_insert(conv);
        }
        self.cold_loaded = true;
        true
    }

    pub fn is_cold_loaded(&self) -> bool {
        self.cold_loaded
    }

    pub fn save_to_path(&mut self, path: &Path) -> Result<(), String> {
        if !self.dirty && !self.ledger_dirty && !self.cold_dirty {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("could not create snapshot cache dir: {err}"))?;
        }

        // Reuse unmodified Ledger / Cold section bytes directly from the
        // backing file before writing so warm saves avoid re-encoding ~4 MB.
        // Never silently truncate an unloaded Ledger or Cold section when the
        // backing file is unreadable or changed underneath.
        let backing_matches = self.backing.as_ref().is_some_and(|b| {
            b.path == path && FileStamp::from_path(&b.path).is_some_and(|s| s == b.stamp)
        });

        let ledger_bytes = if self.ledger_dirty {
            encode_ledger_section(self.agy_ledger.as_ref())
        } else if backing_matches {
            let b = self.backing.as_ref().unwrap();
            if b.ledger_len == 0 {
                Vec::new()
            } else if let Some(bytes) = read_backing_slice(b, b.ledger_offset, b.ledger_len) {
                bytes
            } else if self.ledger_loaded {
                encode_ledger_section(self.agy_ledger.as_ref())
            } else {
                return Err(
                    "could not read backing ledger section while saving snapshot cache".to_string(),
                );
            }
        } else if self.ledger_loaded {
            encode_ledger_section(self.agy_ledger.as_ref())
        } else if self.backing.as_ref().is_some_and(|b| b.ledger_len > 0) {
            if !self.ensure_ledger_loaded() {
                return Err(
                    "could not preserve unloaded ledger section while saving snapshot cache"
                        .to_string(),
                );
            }
            encode_ledger_section(self.agy_ledger.as_ref())
        } else {
            Vec::new()
        };

        let fast_hot_cold = if !self.cold_dirty && backing_matches {
            let b = self.backing.as_ref().unwrap();
            let cold_keys: HashSet<&str> = self
                .compiled_agy
                .as_ref()
                .map(CompiledAgyCache::cold_db_paths)
                .unwrap_or_default();
            if b.cold_len == 0 {
                if cold_keys
                    .iter()
                    .any(|key| self.antigravity.conversations.contains_key(*key))
                {
                    None
                } else {
                    Some((self.encode_hot(&cold_keys), Vec::new()))
                }
            } else if let Some(cold) = read_backing_slice(b, b.cold_offset, b.cold_len) {
                Some((self.encode_hot(&cold_keys), cold))
            } else if self.cold_loaded {
                Some((self.encode_hot(&cold_keys), self.encode_cold(&cold_keys)))
            } else {
                return Err(
                    "could not read backing cold section while saving snapshot cache".to_string(),
                );
            }
        } else {
            None
        };

        let (hot_bytes, cold_bytes) = if let Some(pair) = fast_hot_cold {
            pair
        } else {
            // If cold was never loaded but needs rewriting (e.g. backing changed
            // or cold_dirty), load it first and abort if unreadable so nothing is
            // silently dropped.
            if !self.cold_loaded && self.backing.as_ref().is_some_and(|b| b.cold_len > 0) {
                if !self.ensure_cold_loaded() {
                    return Err(
                        "could not preserve unloaded cold section while saving snapshot cache"
                            .to_string(),
                    );
                }
            }
            let cold_keys: HashSet<&str> = self
                .compiled_agy
                .as_ref()
                .map(CompiledAgyCache::cold_db_paths)
                .unwrap_or_default();
            let hot = self.encode_hot(&cold_keys);
            let cold = self.encode_cold(&cold_keys);
            (hot, cold)
        };

        let mut header = [0u8; CACHE_HEADER_BYTES];
        header[0..8].copy_from_slice(CACHE_MAGIC);
        header[8..12].copy_from_slice(&CACHE_FORMAT_VERSION.to_le_bytes());
        header[12..16].copy_from_slice(&SCHEMA_VERSION.to_le_bytes());
        header[16..24].copy_from_slice(&(hot_bytes.len() as u64).to_le_bytes());
        header[24..32].copy_from_slice(&(ledger_bytes.len() as u64).to_le_bytes());
        header[32..40].copy_from_slice(&(cold_bytes.len() as u64).to_le_bytes());

        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
        {
            let mut out = File::create(&temp)
                .map_err(|err| format!("could not create temporary snapshot cache: {err}"))?;
            out.write_all(&header)
                .and_then(|_| out.write_all(&hot_bytes))
                .and_then(|_| out.write_all(&ledger_bytes))
                .and_then(|_| out.write_all(&cold_bytes))
                .map_err(|err| format!("could not write temporary snapshot cache: {err}"))?;
        }
        if let Err(err) = fs::rename(&temp, path) {
            let _ = fs::remove_file(&temp);
            return Err(format!("could not persist snapshot cache: {err}"));
        }
        if let Some(stamp) = FileStamp::from_path(path) {
            let ledger_offset = CACHE_HEADER_BYTES as u64 + hot_bytes.len() as u64;
            let cold_offset = ledger_offset + ledger_bytes.len() as u64;
            self.backing = Some(LazyCacheBacking {
                path: path.to_path_buf(),
                stamp,
                ledger_offset,
                ledger_len: ledger_bytes.len() as u64,
                cold_offset,
                cold_len: cold_bytes.len() as u64,
            });
        }
        self.dirty = false;
        self.ledger_dirty = false;
        self.cold_dirty = false;
        Ok(())
    }

    #[cfg(test)]
    fn encode_full(&self) -> Vec<u8> {
        let cold_keys: HashSet<&str> = self
            .compiled_agy
            .as_ref()
            .map(CompiledAgyCache::cold_db_paths)
            .unwrap_or_default();
        let hot = self.encode_hot(&cold_keys);
        let ledger = encode_ledger_section(self.agy_ledger.as_ref());
        let cold = self.encode_cold(&cold_keys);
        let mut out = Vec::with_capacity(CACHE_HEADER_BYTES + hot.len() + ledger.len() + cold.len());
        out.extend_from_slice(CACHE_MAGIC);
        out.extend_from_slice(&CACHE_FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&SCHEMA_VERSION.to_le_bytes());
        out.extend_from_slice(&(hot.len() as u64).to_le_bytes());
        out.extend_from_slice(&(ledger.len() as u64).to_le_bytes());
        out.extend_from_slice(&(cold.len() as u64).to_le_bytes());
        out.extend_from_slice(&hot);
        out.extend_from_slice(&ledger);
        out.extend_from_slice(&cold);
        out
    }

    #[cfg(test)]
    fn decode_full(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < CACHE_HEADER_BYTES || &bytes[0..8] != CACHE_MAGIC {
            return None;
        }
        let format_version = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
        let schema_version = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
        if format_version != CACHE_FORMAT_VERSION || schema_version != SCHEMA_VERSION {
            return None;
        }
        let hot_len = usize::try_from(u64::from_le_bytes(bytes[16..24].try_into().ok()?)).ok()?;
        let ledger_len = usize::try_from(u64::from_le_bytes(bytes[24..32].try_into().ok()?)).ok()?;
        let cold_len = usize::try_from(u64::from_le_bytes(bytes[32..40].try_into().ok()?)).ok()?;
        let ledger_start = CACHE_HEADER_BYTES.checked_add(hot_len)?;
        let cold_start = ledger_start.checked_add(ledger_len)?;
        let end = cold_start.checked_add(cold_len)?;
        if end != bytes.len() {
            return None;
        }
        let mut cache = Self::decode_hot(&bytes[CACHE_HEADER_BYTES..ledger_start])?;
        if ledger_len > 0 {
            cache.agy_ledger = decode_ledger_section(&bytes[ledger_start..cold_start])?;
        }
        if cold_len > 0 {
            for (k, v) in decode_cold_section(&bytes[cold_start..end])? {
                cache.antigravity.conversations.entry(k).or_insert(v);
            }
        }
        cache.ledger_loaded = true;
        cache.cold_loaded = true;
        Some(cache)
    }

    fn encode_hot(&self, cold_keys: &HashSet<&str>) -> Vec<u8> {
        let mut strings = StringInterner::default();
        let mut body = BinWriter::with_capacity(64 * 1024);

        // 1. Hot (active/uncompiled) Antigravity conversations
        let hot_convs: Vec<(&String, &CachedAgyConversation)> = self
            .antigravity
            .conversations
            .iter()
            .filter(|(path, _)| !cold_keys.contains(path.as_str()))
            .collect();
        body.write_usize(hot_convs.len());
        for (path, entry) in hot_convs {
            body.write_str(path);
            write_sqlite_stamp(&mut body, entry.stamp);
            write_opt_interned(&mut body, &mut strings, entry.db_workspace_key.as_deref());
            write_messages(&mut body, &mut strings, &entry.messages);
        }

        // 2. Antigravity summaries
        body.write_bool(self.antigravity.summaries.is_some());
        if let Some(summaries) = &self.antigravity.summaries {
            body.write_str(&summaries.path);
            write_sqlite_stamp(&mut body, summaries.stamp);
            body.write_usize(summaries.records.len());
            for (id, rec) in &summaries.records {
                body.write_str(id);
                body.write_opt_str(rec.title.as_deref());
                body.write_opt_str(rec.parent_conversation_id.as_deref());
                write_opt_interned(&mut body, &mut strings, rec.agent_name.as_deref());
                write_opt_interned(&mut body, &mut strings, rec.workspace_key.as_deref());
            }
        }

        // 3. Antigravity hub titles
        body.write_bool(self.antigravity.hub_titles.is_some());
        if let Some(hub) = &self.antigravity.hub_titles {
            body.write_str(&hub.path);
            write_file_stamp(&mut body, hub.stamp);
            body.write_usize(hub.titles.len());
            for (id, title) in &hub.titles {
                body.write_str(id);
                body.write_str(title);
            }
        }

        // 4. Antigravity annotations
        body.write_usize(self.antigravity.annotations.len());
        for (path, entry) in &self.antigravity.annotations {
            body.write_str(path);
            write_file_stamp(&mut body, entry.stamp);
            body.write_opt_str(entry.title.as_deref());
        }

        // 5. Codex files
        body.write_usize(self.codex.files.len());
        for (path, entry) in &self.codex.files {
            body.write_str(path);
            write_file_stamp(&mut body, entry.stamp);
            write_messages(&mut body, &mut strings, &entry.messages);
            body.write_usize(entry.service_tier_snapshots.len());
            for snap in &entry.service_tier_snapshots {
                body.write_i64(snap.timestamp_ms);
                body.write_u8(encode_service_tier(snap.tier));
            }
            body.write_bool(entry.identity.is_some());
            if let Some(id) = &entry.identity {
                body.write_str(&id.physical_id);
                body.write_str(&id.upstream_id);
                body.write_opt_str(id.subagent_parent_id.as_deref());
                body.write_opt_i64(id.started_at_ms);
            }
        }

        // 6. Codex title index
        body.write_bool(self.codex.title_index.is_some());
        if let Some(idx) = &self.codex.title_index {
            body.write_str(&idx.path);
            write_file_stamp(&mut body, idx.stamp);
            body.write_usize(idx.titles.len());
            for (id, title) in &idx.titles {
                body.write_str(id);
                body.write_str(title);
            }
        }

        // 7. Claude files
        body.write_usize(self.claude.files.len());
        for (path, entry) in &self.claude.files {
            body.write_str(path);
            write_file_stamp(&mut body, entry.stamp);
            write_messages(&mut body, &mut strings, &entry.messages);
            body.write_opt_str(entry.custom_title.as_deref());
        }

        // 8. Claude desktop session records
        body.write_usize(self.claude.desktop_files.len());
        for (path, entry) in &self.claude.desktop_files {
            body.write_str(path);
            write_file_stamp(&mut body, entry.stamp);
            body.write_bool(entry.is_local_session);
            body.write_opt_str(entry.cli_session_id.as_deref());
            write_opt_interned(&mut body, &mut strings, entry.effort.as_deref());
            body.write_opt_str(entry.title.as_deref());
            body.write_usize(entry.prior_cli_session_ids.len());
            for prior in &entry.prior_cli_session_ids {
                body.write_str(prior);
            }
        }

        // 9. Grok files
        body.write_usize(self.grok_files.len());
        for (path, entry) in &self.grok_files {
            body.write_str(path);
            write_file_stamp(&mut body, entry.updates_stamp);
            write_opt_file_stamp(&mut body, entry.summary_stamp);
            write_opt_file_stamp(&mut body, entry.signals_stamp);
            write_messages(&mut body, &mut strings, &entry.messages);
            body.write_opt_str(entry.title.as_deref());
        }

        // 10. Pi files
        write_titled_files(&mut body, &mut strings, &self.pi_files);

        // 11. WorkBuddy files
        write_titled_files(&mut body, &mut strings, &self.workbuddy_files);

        // 12. With DB
        body.write_bool(self.with_db.is_some());
        if let Some(with_db) = &self.with_db {
            body.write_str(&with_db.path);
            write_sqlite_stamp(&mut body, with_db.stamp);
            write_messages(&mut body, &mut strings, &with_db.messages);
        }

        // 13. OpenCode DB
        body.write_bool(self.opencode_db.is_some());
        if let Some(oc) = &self.opencode_db {
            body.write_str(&oc.path);
            write_sqlite_stamp(&mut body, oc.stamp);
            write_messages(&mut body, &mut strings, &oc.messages);
            body.write_usize(oc.titles.len());
            for (id, title) in &oc.titles {
                body.write_str(id);
                body.write_str(title);
            }
        }

        // 14. Pre-aggregated historical Antigravity roots
        body.write_bool(self.compiled_agy.is_some());
        if let Some(compiled) = &self.compiled_agy {
            write_compiled_agy(&mut body, &mut strings, compiled);
        }

        let mut out = BinWriter::with_capacity(body.buf.len() + strings.byte_estimate() + 16);
        out.write_usize(strings.values.len());
        for s in &strings.values {
            out.write_str(s);
        }
        out.write_raw(&body.buf);
        out.buf
    }

    fn encode_cold(&self, cold_keys: &HashSet<&str>) -> Vec<u8> {
        let cold_convs: Vec<(&String, &CachedAgyConversation)> = self
            .antigravity
            .conversations
            .iter()
            .filter(|(path, _)| cold_keys.contains(path.as_str()))
            .collect();
        if cold_convs.is_empty() {
            return Vec::new();
        }
        let mut strings = StringInterner::default();
        let mut body = BinWriter::with_capacity(256 * 1024);
        body.write_usize(cold_convs.len());
        for (path, entry) in cold_convs {
            body.write_str(path);
            write_sqlite_stamp(&mut body, entry.stamp);
            write_opt_interned(&mut body, &mut strings, entry.db_workspace_key.as_deref());
            write_messages(&mut body, &mut strings, &entry.messages);
        }
        let mut out = BinWriter::with_capacity(body.buf.len() + strings.byte_estimate() + 16);
        out.write_usize(strings.values.len());
        for s in &strings.values {
            out.write_str(s);
        }
        out.write_raw(&body.buf);
        out.buf
    }

    fn decode_hot(bytes: &[u8]) -> Option<Self> {
        let mut r = BinReader::new(bytes);
        let string_count = r.read_len()?;
        let mut strings = Vec::with_capacity(string_count.min(65_536));
        for _ in 0..string_count {
            strings.push(r.read_str()?.to_string());
        }

        let mut cache = Self::default();

        // 1. Hot Antigravity conversations
        let count = r.read_len()?;
        cache.antigravity.conversations.reserve(count.min(4096));
        for _ in 0..count {
            let path = r.read_str()?.to_string();
            let stamp = read_sqlite_stamp(&mut r)?;
            let db_workspace_key = read_opt_interned(&mut r, &strings)?;
            let messages = read_messages(&mut r, &strings)?;
            cache.antigravity.conversations.insert(
                path,
                CachedAgyConversation {
                    stamp,
                    db_workspace_key,
                    messages,
                },
            );
        }

        // 2. Antigravity summaries
        if r.read_bool()? {
            let path = r.read_str()?.to_string();
            let stamp = read_sqlite_stamp(&mut r)?;
            let rec_count = r.read_len()?;
            let mut records = HashMap::with_capacity(rec_count.min(65_536));
            for _ in 0..rec_count {
                let id = r.read_str()?.to_string();
                let title = r.read_opt_string()?;
                let parent_conversation_id = r.read_opt_string()?;
                let agent_name = read_opt_interned(&mut r, &strings)?;
                let workspace_key = read_opt_interned(&mut r, &strings)?;
                records.insert(
                    id,
                    CachedAgySummaryRecord {
                        title,
                        parent_conversation_id,
                        agent_name,
                        workspace_key,
                    },
                );
            }
            cache.antigravity.summaries = Some(CachedAgySummaries {
                path,
                stamp,
                records,
            });
        }

        // 3. Antigravity hub titles
        if r.read_bool()? {
            let path = r.read_str()?.to_string();
            let stamp = read_file_stamp(&mut r)?;
            let n = r.read_len()?;
            let mut titles = Vec::with_capacity(n.min(65_536));
            for _ in 0..n {
                titles.push((r.read_str()?.to_string(), r.read_str()?.to_string()));
            }
            cache.antigravity.hub_titles = Some(CachedAgyHubTitles {
                path,
                stamp,
                titles,
            });
        }

        // 4. Antigravity annotations
        let count = r.read_len()?;
        cache.antigravity.annotations.reserve(count.min(4096));
        for _ in 0..count {
            let path = r.read_str()?.to_string();
            let stamp = read_file_stamp(&mut r)?;
            let title = r.read_opt_string()?;
            cache
                .antigravity
                .annotations
                .insert(path, CachedAnnotationTitle { stamp, title });
        }

        // 5. Codex files
        let count = r.read_len()?;
        cache.codex.files.reserve(count.min(4096));
        for _ in 0..count {
            let path = r.read_str()?.to_string();
            let stamp = read_file_stamp(&mut r)?;
            let messages = read_messages(&mut r, &strings)?;
            let snap_count = r.read_len()?;
            let mut service_tier_snapshots = Vec::with_capacity(snap_count.min(4096));
            for _ in 0..snap_count {
                let timestamp_ms = r.read_i64()?;
                let tier = decode_service_tier(r.read_u8()?)?;
                service_tier_snapshots.push(CachedServiceTierSnapshot { timestamp_ms, tier });
            }
            let identity = if r.read_bool()? {
                Some(CachedCodexIdentity {
                    physical_id: r.read_str()?.to_string(),
                    upstream_id: r.read_str()?.to_string(),
                    subagent_parent_id: r.read_opt_string()?,
                    started_at_ms: r.read_opt_i64()?,
                })
            } else {
                None
            };
            cache.codex.files.insert(
                path,
                CachedCodexFile {
                    stamp,
                    messages,
                    service_tier_snapshots,
                    identity,
                },
            );
        }

        // 6. Codex title index
        if r.read_bool()? {
            let path = r.read_str()?.to_string();
            let stamp = read_file_stamp(&mut r)?;
            let n = r.read_len()?;
            let mut titles = HashMap::with_capacity(n.min(65_536));
            for _ in 0..n {
                titles.insert(r.read_str()?.to_string(), r.read_str()?.to_string());
            }
            cache.codex.title_index = Some(CachedCodexTitleIndex {
                path,
                stamp,
                titles,
            });
        }

        // 7. Claude files
        let count = r.read_len()?;
        cache.claude.files.reserve(count.min(4096));
        for _ in 0..count {
            let path = r.read_str()?.to_string();
            let stamp = read_file_stamp(&mut r)?;
            let messages = read_messages(&mut r, &strings)?;
            let custom_title = r.read_opt_string()?;
            cache.claude.files.insert(
                path,
                CachedClaudeFile {
                    stamp,
                    messages,
                    custom_title,
                },
            );
        }

        // 8. Claude desktop session records
        let count = r.read_len()?;
        cache.claude.desktop_files.reserve(count.min(4096));
        for _ in 0..count {
            let path = r.read_str()?.to_string();
            let stamp = read_file_stamp(&mut r)?;
            let is_local_session = r.read_bool()?;
            let cli_session_id = r.read_opt_string()?;
            let effort = read_opt_interned(&mut r, &strings)?;
            let title = r.read_opt_string()?;
            let prior_len = r.read_len()?;
            let mut prior_cli_session_ids = Vec::with_capacity(prior_len.min(64));
            for _ in 0..prior_len {
                prior_cli_session_ids.push(r.read_str()?.to_string());
            }
            cache.claude.desktop_files.insert(
                path,
                CachedClaudeDesktopRecord {
                    stamp,
                    is_local_session,
                    cli_session_id,
                    effort,
                    title,
                    prior_cli_session_ids,
                },
            );
        }

        // 9. Grok files
        let count = r.read_len()?;
        cache.grok_files.reserve(count.min(4096));
        for _ in 0..count {
            let path = r.read_str()?.to_string();
            let updates_stamp = read_file_stamp(&mut r)?;
            let summary_stamp = read_opt_file_stamp(&mut r)?;
            let signals_stamp = read_opt_file_stamp(&mut r)?;
            let messages = read_messages(&mut r, &strings)?;
            let title = r.read_opt_string()?;
            cache.grok_files.insert(
                path,
                CachedGrokFile {
                    updates_stamp,
                    summary_stamp,
                    signals_stamp,
                    messages,
                    title,
                },
            );
        }

        // 10. Pi files
        cache.pi_files = read_titled_files(&mut r, &strings)?;

        // 11. WorkBuddy files
        cache.workbuddy_files = read_titled_files(&mut r, &strings)?;

        // 12. With DB
        if r.read_bool()? {
            let path = r.read_str()?.to_string();
            let stamp = read_sqlite_stamp(&mut r)?;
            let messages = read_messages(&mut r, &strings)?;
            cache.with_db = Some(CachedWithDb {
                path,
                stamp,
                messages,
            });
        }

        // 13. OpenCode DB
        if r.read_bool()? {
            let path = r.read_str()?.to_string();
            let stamp = read_sqlite_stamp(&mut r)?;
            let messages = read_messages(&mut r, &strings)?;
            let n = r.read_len()?;
            let mut titles = Vec::with_capacity(n.min(65_536));
            for _ in 0..n {
                titles.push((r.read_str()?.to_string(), r.read_str()?.to_string()));
            }
            cache.opencode_db = Some(CachedOpenCodeDb {
                path,
                stamp,
                messages,
                titles,
            });
        }

        // 14. Compiled historical Antigravity roots
        if r.read_bool()? {
            cache.compiled_agy = Some(read_compiled_agy(&mut r, &strings)?);
        }

        if r.pos != bytes.len() {
            return None;
        }
        Some(cache)
    }
}

fn read_backing_slice(backing: &LazyCacheBacking, offset: u64, len: u64) -> Option<Vec<u8>> {
    let len_usize = usize::try_from(len).ok()?;
    let mut file = File::open(&backing.path).ok()?;
    let meta = file.metadata().ok()?;
    if FileStamp::from_metadata(&meta) != Some(backing.stamp) {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len_usize];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn encode_ledger_section(ledger: Option<&CachedLedgerFile>) -> Vec<u8> {
    let Some(ledger_file) = ledger else {
        return Vec::new();
    };
    let mut body = BinWriter::with_capacity(64 * 1024);
    body.write_str(&ledger_file.path);
    write_file_stamp(&mut body, ledger_file.stamp);
    write_compact_ledger(&mut body, &ledger_file.ledger);
    body.buf
}

fn decode_ledger_section(bytes: &[u8]) -> Option<Option<CachedLedgerFile>> {
    if bytes.is_empty() {
        return Some(None);
    }
    let mut r = BinReader::new(bytes);
    let path = r.read_str()?.to_string();
    let stamp = read_file_stamp(&mut r)?;
    let ledger = read_compact_ledger(&mut r)?;
    if r.pos != bytes.len() {
        return None;
    }
    Some(Some(CachedLedgerFile {
        path,
        stamp,
        ledger,
    }))
}

fn decode_cold_section(bytes: &[u8]) -> Option<Vec<(String, CachedAgyConversation)>> {
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    let mut r = BinReader::new(bytes);
    let string_count = r.read_len()?;
    let mut strings = Vec::with_capacity(string_count.min(65_536));
    for _ in 0..string_count {
        strings.push(r.read_str()?.to_string());
    }
    let count = r.read_len()?;
    let mut out = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let path = r.read_str()?.to_string();
        let stamp = read_sqlite_stamp(&mut r)?;
        let db_workspace_key = read_opt_interned(&mut r, &strings)?;
        let messages = read_messages(&mut r, &strings)?;
        out.push((
            path,
            CachedAgyConversation {
                stamp,
                db_workspace_key,
                messages,
            },
        ));
    }
    if r.pos != bytes.len() {
        return None;
    }
    Some(out)
}

#[derive(Default)]
struct StringInterner {
    map: HashMap<String, u32>,
    values: Vec<String>,
    total_bytes: usize,
}

impl StringInterner {
    fn intern(&mut self, value: &str) -> u32 {
        if let Some(&id) = self.map.get(value) {
            return id;
        }
        let id = self.values.len() as u32;
        self.total_bytes += value.len() + 4;
        self.values.push(value.to_string());
        self.map.insert(value.to_string(), id);
        id
    }

    fn byte_estimate(&self) -> usize {
        self.total_bytes
    }
}

struct BinWriter {
    buf: Vec<u8>,
}

impl BinWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn write_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    fn write_u64(&mut self, mut v: u64) {
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            self.buf.push(byte);
            if v == 0 {
                break;
            }
        }
    }

    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }

    fn write_i64(&mut self, v: i64) {
        let zigzag = ((v << 1) ^ (v >> 63)) as u64;
        self.write_u64(zigzag);
    }

    fn write_opt_i64(&mut self, v: Option<i64>) {
        match v {
            Some(val) => {
                self.write_u8(1);
                self.write_i64(val);
            }
            None => self.write_u8(0),
        }
    }

    fn write_f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn write_opt_f64(&mut self, v: Option<f64>) {
        match v {
            Some(val) => {
                self.write_u8(1);
                self.write_f64(val);
            }
            None => self.write_u8(0),
        }
    }

    fn write_str(&mut self, s: &str) {
        self.write_usize(s.len());
        self.buf.extend_from_slice(s.as_bytes());
    }

    fn write_opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(val) => {
                self.write_u8(1);
                self.write_str(val);
            }
            None => self.write_u8(0),
        }
    }
}

struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let slice = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn read_u8(&mut self) -> Option<u8> {
        let b = *self.buf.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    fn read_bool(&mut self) -> Option<bool> {
        match self.read_u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    fn read_u64(&mut self) -> Option<u64> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = self.read_u8()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
    }

    fn read_len(&mut self) -> Option<usize> {
        let len = usize::try_from(self.read_u64()?).ok()?;
        (len <= MAX_COLLECTION_LEN).then_some(len)
    }

    fn read_i64(&mut self) -> Option<i64> {
        let raw = self.read_u64()?;
        Some(((raw >> 1) as i64) ^ (-((raw & 1) as i64)))
    }

    fn read_opt_i64(&mut self) -> Option<Option<i64>> {
        if self.read_bool()? {
            Some(Some(self.read_i64()?))
        } else {
            Some(None)
        }
    }

    fn read_f64(&mut self) -> Option<f64> {
        let bytes: [u8; 8] = self.read_bytes(8)?.try_into().ok()?;
        Some(f64::from_le_bytes(bytes))
    }

    fn read_opt_f64(&mut self) -> Option<Option<f64>> {
        if self.read_bool()? {
            Some(Some(self.read_f64()?))
        } else {
            Some(None)
        }
    }

    fn read_str(&mut self) -> Option<&'a str> {
        let len = usize::try_from(self.read_u64()?).ok()?;
        if len > MAX_STRING_BYTES {
            return None;
        }
        let slice = self.read_bytes(len)?;
        std::str::from_utf8(slice).ok()
    }

    fn read_opt_string(&mut self) -> Option<Option<String>> {
        if self.read_bool()? {
            Some(Some(self.read_str()?.to_string()))
        } else {
            Some(None)
        }
    }
}

fn write_interned(w: &mut BinWriter, strings: &mut StringInterner, s: &str) {
    let id = strings.intern(s);
    w.write_u64(u64::from(id));
}

fn read_interned(r: &mut BinReader<'_>, strings: &[String]) -> Option<String> {
    let idx = usize::try_from(r.read_u64()?).ok()?;
    strings.get(idx).cloned()
}

fn write_opt_interned(w: &mut BinWriter, strings: &mut StringInterner, s: Option<&str>) {
    match s {
        Some(val) => {
            w.write_u8(1);
            write_interned(w, strings, val);
        }
        None => w.write_u8(0),
    }
}

fn read_opt_interned(r: &mut BinReader<'_>, strings: &[String]) -> Option<Option<String>> {
    if r.read_bool()? {
        Some(Some(read_interned(r, strings)?))
    } else {
        Some(None)
    }
}

fn write_file_stamp(w: &mut BinWriter, stamp: FileStamp) {
    w.write_u64(stamp.len);
    w.write_i64(stamp.mtime_secs);
    w.write_u64(u64::from(stamp.mtime_nanos));
}

fn read_file_stamp(r: &mut BinReader<'_>) -> Option<FileStamp> {
    Some(FileStamp {
        len: r.read_u64()?,
        mtime_secs: r.read_i64()?,
        mtime_nanos: u32::try_from(r.read_u64()?).ok()?,
    })
}

fn write_opt_file_stamp(w: &mut BinWriter, stamp: Option<FileStamp>) {
    match stamp {
        Some(s) => {
            w.write_u8(1);
            write_file_stamp(w, s);
        }
        None => w.write_u8(0),
    }
}

fn read_opt_file_stamp(r: &mut BinReader<'_>) -> Option<Option<FileStamp>> {
    if r.read_bool()? {
        Some(Some(read_file_stamp(r)?))
    } else {
        Some(None)
    }
}

fn write_sqlite_stamp(w: &mut BinWriter, stamp: SqliteStamp) {
    write_file_stamp(w, stamp.db);
    write_opt_file_stamp(w, stamp.wal);
    if stamp.wal.is_some() {
        w.write_u64(stamp.wal_salt);
    }
}

fn read_sqlite_stamp(r: &mut BinReader<'_>) -> Option<SqliteStamp> {
    let db = read_file_stamp(r)?;
    let wal = read_opt_file_stamp(r)?;
    let wal_salt = if wal.is_some() { r.read_u64()? } else { 0 };
    Some(SqliteStamp { db, wal, wal_salt })
}

fn write_naive_date(w: &mut BinWriter, d: NaiveDate) {
    w.write_i64(i64::from(d.year()));
    w.write_u8(d.month() as u8);
    w.write_u8(d.day() as u8);
}

fn read_naive_date(r: &mut BinReader<'_>) -> Option<NaiveDate> {
    let y = i32::try_from(r.read_i64()?).ok()?;
    let m = u32::from(r.read_u8()?);
    let d = u32::from(r.read_u8()?);
    NaiveDate::from_ymd_opt(y, m, d)
}

fn write_token_breakdown(w: &mut BinWriter, t: &ActivityTokenBreakdown) {
    w.write_i64(t.input);
    w.write_i64(t.output);
    w.write_i64(t.cache_read);
    w.write_i64(t.cache_write);
    w.write_i64(t.reasoning);
}

fn read_token_breakdown(r: &mut BinReader<'_>) -> Option<ActivityTokenBreakdown> {
    Some(ActivityTokenBreakdown {
        input: r.read_i64()?,
        output: r.read_i64()?,
        cache_read: r.read_i64()?,
        cache_write: r.read_i64()?,
        reasoning: r.read_i64()?,
    })
}

fn write_opt_token_costs(w: &mut BinWriter, tc: Option<&TokenCostBreakdown>) {
    match tc {
        Some(tc) => {
            w.write_u8(1);
            w.write_f64(tc.input);
            w.write_f64(tc.output);
            w.write_f64(tc.cache_read);
            w.write_f64(tc.cache_write);
            w.write_f64(tc.reasoning);
        }
        None => w.write_u8(0),
    }
}

fn read_opt_token_costs(r: &mut BinReader<'_>) -> Option<Option<TokenCostBreakdown>> {
    if r.read_bool()? {
        Some(Some(TokenCostBreakdown {
            input: r.read_f64()?,
            output: r.read_f64()?,
            cache_read: r.read_f64()?,
            cache_write: r.read_f64()?,
            reasoning: r.read_f64()?,
        }))
    } else {
        Some(None)
    }
}

fn write_compiled_totals(w: &mut BinWriter, t: &CompiledTotalsAgg) {
    write_token_breakdown(w, &t.tokens);
    w.write_f64(t.cost_usd);
    write_opt_token_costs(w, t.token_costs_complete.as_ref());
    w.write_bool(t.saw_request);
    w.write_i64(t.generated_tokens);
    w.write_i64(t.model_duration_ms);
    w.write_f64(t.first_token_total_ms);
    w.write_usize(t.first_token_sample_count);
    w.write_usize(t.turn_count);
    w.write_bool(t.has_session);
}

fn read_compiled_totals(r: &mut BinReader<'_>) -> Option<CompiledTotalsAgg> {
    Some(CompiledTotalsAgg {
        tokens: read_token_breakdown(r)?,
        cost_usd: r.read_f64()?,
        token_costs_complete: read_opt_token_costs(r)?,
        saw_request: r.read_bool()?,
        generated_tokens: r.read_i64()?,
        model_duration_ms: r.read_i64()?,
        first_token_total_ms: r.read_f64()?,
        first_token_sample_count: r.read_len()?,
        turn_count: r.read_len()?,
        has_session: r.read_bool()?,
    })
}

fn write_opt_compiled_totals(w: &mut BinWriter, t: Option<&CompiledTotalsAgg>) {
    match t {
        Some(val) => {
            w.write_u8(1);
            write_compiled_totals(w, val);
        }
        None => w.write_u8(0),
    }
}

fn read_opt_compiled_totals(r: &mut BinReader<'_>) -> Option<Option<CompiledTotalsAgg>> {
    if r.read_bool()? {
        Some(Some(read_compiled_totals(r)?))
    } else {
        Some(None)
    }
}

fn write_opt_context_occupancy(w: &mut BinWriter, ctx: Option<&ContextOccupancy>) {
    match ctx {
        Some(c) => {
            w.write_u8(1);
            w.write_i64(c.prompt_tokens);
            w.write_opt_i64(c.context_window);
            w.write_opt_f64(c.percent);
            w.write_opt_i64(c.system_tokens);
            w.write_opt_i64(c.message_tokens);
        }
        None => w.write_u8(0),
    }
}

fn read_opt_context_occupancy(r: &mut BinReader<'_>) -> Option<Option<ContextOccupancy>> {
    if r.read_bool()? {
        Some(Some(ContextOccupancy {
            prompt_tokens: r.read_i64()?,
            context_window: r.read_opt_i64()?,
            percent: r.read_opt_f64()?,
            system_tokens: r.read_opt_i64()?,
            message_tokens: r.read_opt_i64()?,
        }))
    } else {
        Some(None)
    }
}

fn write_request_summary(w: &mut BinWriter, strings: &mut StringInterner, req: &RequestSummary) {
    w.write_str(&req.id);
    write_interned(w, strings, &req.platform);
    write_interned(w, strings, &req.session_id);
    write_interned(w, strings, &req.physical_session_id);
    w.write_bool(req.is_subagent);
    write_opt_interned(w, strings, req.agent.as_deref());
    write_interned(w, strings, &req.model);
    write_opt_interned(w, strings, req.reasoning_effort.as_deref());
    write_interned(w, strings, &req.provider);
    w.write_i64(req.started_at_ms);
    w.write_i64(req.ended_at_ms);
    w.write_opt_i64(req.duration_ms);
    w.write_opt_i64(req.model_duration_ms);
    match req.generation_metrics {
        Some(gm) => {
            w.write_u8(1);
            w.write_i64(gm.generated_tokens);
            w.write_i64(gm.duration_ms);
        }
        None => w.write_u8(0),
    }
    w.write_opt_i64(req.time_to_first_token_ms);
    write_token_breakdown(w, &req.tokens);
    w.write_f64(req.cost_usd);
    w.write_u8(match req.cost_source {
        ActivityCostSource::Unknown => 0,
        ActivityCostSource::ProviderReported => 1,
        ActivityCostSource::Estimated => 2,
    });
    w.write_u8(match req.service_tier {
        ActivityServiceTier::Unknown => 0,
        ActivityServiceTier::Standard => 1,
        ActivityServiceTier::Fast => 2,
        ActivityServiceTier::Ultrafast => 3,
        ActivityServiceTier::Mixed => 4,
    });
    write_opt_interned(w, strings, req.session_path.as_deref());
    w.write_opt_str(req.prompt_preview.as_deref());
    w.write_opt_str(req.output_preview.as_deref());
    write_opt_interned(w, strings, req.account_id.as_deref());
    write_opt_interned(w, strings, req.account_label.as_deref());
    write_opt_context_occupancy(w, req.context.as_ref());
    w.write_usize(req.contributions.len());
    for child in &req.contributions {
        write_request_summary(w, strings, child);
    }
}

fn read_request_summary(
    r: &mut BinReader<'_>,
    strings: &[String],
    depth: usize,
) -> Option<RequestSummary> {
    if depth > 4 {
        return None;
    }
    let id = r.read_str()?.to_string();
    let platform = read_interned(r, strings)?;
    let session_id = read_interned(r, strings)?;
    let physical_session_id = read_interned(r, strings)?;
    let is_subagent = r.read_bool()?;
    let agent = read_opt_interned(r, strings)?;
    let model = read_interned(r, strings)?;
    let reasoning_effort = read_opt_interned(r, strings)?;
    let provider = read_interned(r, strings)?;
    let started_at_ms = r.read_i64()?;
    let ended_at_ms = r.read_i64()?;
    let duration_ms = r.read_opt_i64()?;
    let model_duration_ms = r.read_opt_i64()?;
    let generation_metrics = if r.read_bool()? {
        Some(GenerationMetrics {
            generated_tokens: r.read_i64()?,
            duration_ms: r.read_i64()?,
        })
    } else {
        None
    };
    let time_to_first_token_ms = r.read_opt_i64()?;
    let tokens = read_token_breakdown(r)?;
    let cost_usd = r.read_f64()?;
    let cost_source = match r.read_u8()? {
        0 => ActivityCostSource::Unknown,
        1 => ActivityCostSource::ProviderReported,
        2 => ActivityCostSource::Estimated,
        _ => return None,
    };
    let service_tier = match r.read_u8()? {
        0 => ActivityServiceTier::Unknown,
        1 => ActivityServiceTier::Standard,
        2 => ActivityServiceTier::Fast,
        3 => ActivityServiceTier::Ultrafast,
        4 => ActivityServiceTier::Mixed,
        _ => return None,
    };
    let session_path = read_opt_interned(r, strings)?;
    let prompt_preview = r.read_opt_string()?;
    let output_preview = r.read_opt_string()?;
    let account_id = read_opt_interned(r, strings)?;
    let account_label = read_opt_interned(r, strings)?;
    let context = read_opt_context_occupancy(r)?;
    let contrib_len = r.read_len()?;
    let mut contributions = Vec::with_capacity(contrib_len.min(4096));
    for _ in 0..contrib_len {
        contributions.push(read_request_summary(r, strings, depth + 1)?);
    }
    Some(RequestSummary {
        id,
        platform,
        session_id,
        physical_session_id,
        is_subagent,
        agent,
        model,
        reasoning_effort,
        provider,
        started_at_ms,
        ended_at_ms,
        duration_ms,
        model_duration_ms,
        generation_metrics,
        time_to_first_token_ms,
        tokens,
        cost_usd,
        cost_source,
        service_tier,
        session_path,
        prompt_preview,
        output_preview,
        account_id,
        account_label,
        context,
        contributions,
    })
}

fn write_session_summary(w: &mut BinWriter, strings: &mut StringInterner, s: &SessionSummary) {
    write_interned(w, strings, &s.id);
    write_interned(w, strings, &s.platform);
    w.write_opt_str(s.title.as_deref());
    write_opt_interned(w, strings, s.workspace_path.as_deref());
    write_opt_interned(w, strings, s.workspace_label.as_deref());
    w.write_i64(s.started_at_ms);
    w.write_i64(s.ended_at_ms);
    write_token_breakdown(w, &s.tokens);
    w.write_f64(s.cost_usd);
    w.write_usize(s.models.len());
    for m in &s.models {
        write_interned(w, strings, m);
    }
    w.write_usize(s.requests.len());
    for req in &s.requests {
        write_request_summary(w, strings, req);
    }
    write_opt_interned(w, strings, s.account_id.as_deref());
    write_opt_interned(w, strings, s.account_label.as_deref());
    write_opt_context_occupancy(w, s.context.as_ref());
}

fn read_session_summary(r: &mut BinReader<'_>, strings: &[String]) -> Option<SessionSummary> {
    let id = read_interned(r, strings)?;
    let platform = read_interned(r, strings)?;
    let title = r.read_opt_string()?;
    let workspace_path = read_opt_interned(r, strings)?;
    let workspace_label = read_opt_interned(r, strings)?;
    let started_at_ms = r.read_i64()?;
    let ended_at_ms = r.read_i64()?;
    let tokens = read_token_breakdown(r)?;
    let cost_usd = r.read_f64()?;
    let model_len = r.read_len()?;
    let mut models = Vec::with_capacity(model_len.min(64));
    for _ in 0..model_len {
        models.push(read_interned(r, strings)?);
    }
    let req_len = r.read_len()?;
    let mut requests = Vec::with_capacity(req_len.min(4096));
    for _ in 0..req_len {
        requests.push(read_request_summary(r, strings, 0)?);
    }
    let account_id = read_opt_interned(r, strings)?;
    let account_label = read_opt_interned(r, strings)?;
    let context = read_opt_context_occupancy(r)?;
    Some(SessionSummary {
        id,
        platform,
        title,
        workspace_path,
        workspace_label,
        started_at_ms,
        ended_at_ms,
        tokens,
        cost_usd,
        models,
        requests,
        account_id,
        account_label,
        context,
    })
}

fn write_compiled_days(w: &mut BinWriter, strings: &mut StringInterner, days: &[CompiledDayAgg]) {
    w.write_usize(days.len());
    for day in days {
        write_naive_date(w, day.date);
        write_token_breakdown(w, &day.tokens);
        w.write_f64(day.cost_usd);
        write_opt_token_costs(w, day.token_costs_complete.as_ref());
        w.write_bool(day.saw_request);
        w.write_i64(day.generated_tokens);
        w.write_i64(day.model_duration_ms);
        w.write_f64(day.first_token_total_ms);
        w.write_usize(day.first_token_sample_count);
        w.write_usize(day.turn_count);
        w.write_usize(day.models.len());
        for m in &day.models {
            write_interned(w, strings, &m.provider);
            write_interned(w, strings, &m.model);
            write_token_breakdown(w, &m.tokens);
            w.write_f64(m.cost_usd);
            w.write_usize(m.turn_count);
        }
    }
}

fn read_compiled_days(r: &mut BinReader<'_>, strings: &[String]) -> Option<Vec<CompiledDayAgg>> {
    let day_len = r.read_len()?;
    let mut root_days = Vec::with_capacity(day_len.min(64));
    for _ in 0..day_len {
        let date = read_naive_date(r)?;
        let tokens = read_token_breakdown(r)?;
        let cost_usd = r.read_f64()?;
        let token_costs_complete = read_opt_token_costs(r)?;
        let saw_request = r.read_bool()?;
        let generated_tokens = r.read_i64()?;
        let model_duration_ms = r.read_i64()?;
        let first_token_total_ms = r.read_f64()?;
        let first_token_sample_count = r.read_len()?;
        let turn_count = r.read_len()?;
        let model_len = r.read_len()?;
        let mut models = Vec::with_capacity(model_len.min(64));
        for _ in 0..model_len {
            models.push(CompiledModelAgg {
                provider: read_interned(r, strings)?,
                model: read_interned(r, strings)?,
                tokens: read_token_breakdown(r)?,
                cost_usd: r.read_f64()?,
                turn_count: r.read_len()?,
            });
        }
        root_days.push(CompiledDayAgg {
            date,
            tokens,
            cost_usd,
            token_costs_complete,
            saw_request,
            generated_tokens,
            model_duration_ms,
            first_token_total_ms,
            first_token_sample_count,
            turn_count,
            models,
        });
    }
    Some(root_days)
}

fn write_compiled_agy(w: &mut BinWriter, strings: &mut StringInterner, c: &CompiledAgyCache) {
    // Env key
    w.write_usize(c.env_key.days);
    write_naive_date(w, c.env_key.today);
    w.write_u8(match c.env_key.tz {
        StatisticsTimeZone::Utc => 0,
        StatisticsTimeZone::Local => 1,
    });
    w.write_opt_i64(c.env_key.codex_weekly_reset_ms);
    w.write_opt_i64(c.env_key.claude_weekly_reset_ms);
    w.write_opt_i64(c.env_key.grok_weekly_reset_ms);
    w.write_opt_i64(c.env_key.antigravity_weekly_reset_ms);
    w.write_u64(c.env_key.pricing_sig);
    w.write_u64(c.env_key.profiles_sig);
    w.write_u64(c.env_key.openrouter_windows_sig);

    w.write_opt_str(c.ledger_path.as_deref());
    write_opt_file_stamp(w, c.ledger_stamp);
    w.write_opt_i64(c.next_ledger_expiry_check_ms);

    w.write_usize(c.static_used_account_ids.len());
    for id in &c.static_used_account_ids {
        write_interned(w, strings, id);
    }

    w.write_usize(c.empty_dbs.len());
    for (path, stamp) in &c.empty_dbs {
        w.write_str(path);
        write_sqlite_stamp(w, *stamp);
    }

    w.write_usize(c.roots.len());
    for root in &c.roots {
        w.write_str(&root.root_id);
        w.write_usize(root.member_stamps.len());
        for (path, stamp) in &root.member_stamps {
            w.write_str(path);
            write_sqlite_stamp(w, *stamp);
        }
        w.write_u64(root.lineage_sig);
        w.write_i64(root.max_timestamp_ms);
        w.write_opt_i64(root.min_ledger_last_seen_ms);
        write_opt_interned(w, strings, root.single_account_id.as_deref());
        w.write_usize(root.unpriced_models.len());
        for model in &root.unpriced_models {
            write_interned(w, strings, model);
        }
        write_compiled_days(w, strings, &root.days);
        write_compiled_totals(w, &root.range_totals);
        write_opt_compiled_totals(w, root.today_totals.as_ref());
        match root.today_session.as_ref() {
            Some(session) => {
                w.write_u8(1);
                write_session_summary(w, strings, session);
            }
            None => w.write_u8(0),
        }
        write_opt_compiled_totals(w, root.codex_top_weekly.as_ref());
        write_opt_compiled_totals(w, root.platform_weekly.as_ref());
        write_opt_compiled_totals(w, root.account_weekly.as_ref());
        w.write_usize(root.account_slices.len());
        for slice in &root.account_slices {
            write_interned(w, strings, &slice.account_id);
            write_compiled_days(w, strings, &slice.days);
            write_compiled_totals(w, &slice.range_totals);
            write_opt_compiled_totals(w, slice.today_totals.as_ref());
            write_opt_compiled_totals(w, slice.account_weekly.as_ref());
        }
    }

    w.write_usize(c.hot_ledger.len());
    let mut prev_key: &[u8] = &[];
    let mut prev_seen: i64 = 0;
    for entry in &c.hot_ledger {
        let kb = entry.key.as_bytes();
        let common = prev_key
            .iter()
            .zip(kb.iter())
            .take_while(|(a, b)| a == b)
            .count();
        w.write_usize(common);
        let suffix = &kb[common..];
        w.write_usize(suffix.len());
        w.write_raw(suffix);
        write_interned(w, strings, &entry.account_id);
        match entry.last_seen_ms {
            Some(ms) => {
                w.write_u8(1);
                w.write_i64(ms.wrapping_sub(prev_seen));
                prev_seen = ms;
            }
            None => w.write_u8(0),
        }
        prev_key = kb;
    }
}

fn read_compiled_agy(r: &mut BinReader<'_>, strings: &[String]) -> Option<CompiledAgyCache> {
    let days = r.read_len()?;
    let today = read_naive_date(r)?;
    let tz = match r.read_u8()? {
        0 => StatisticsTimeZone::Utc,
        1 => StatisticsTimeZone::Local,
        _ => return None,
    };
    let env_key = CompiledEnvKey {
        days,
        today,
        tz,
        codex_weekly_reset_ms: r.read_opt_i64()?,
        claude_weekly_reset_ms: r.read_opt_i64()?,
        grok_weekly_reset_ms: r.read_opt_i64()?,
        antigravity_weekly_reset_ms: r.read_opt_i64()?,
        pricing_sig: r.read_u64()?,
        profiles_sig: r.read_u64()?,
        openrouter_windows_sig: r.read_u64()?,
    };
    let ledger_path = r.read_opt_string()?;
    let ledger_stamp = read_opt_file_stamp(r)?;
    let next_ledger_expiry_check_ms = r.read_opt_i64()?;

    let static_acct_len = r.read_len()?;
    let mut static_used_account_ids = Vec::with_capacity(static_acct_len.min(64));
    for _ in 0..static_acct_len {
        static_used_account_ids.push(read_interned(r, strings)?);
    }

    let empty_len = r.read_len()?;
    let mut empty_dbs = Vec::with_capacity(empty_len.min(4096));
    for _ in 0..empty_len {
        empty_dbs.push((r.read_str()?.to_string(), read_sqlite_stamp(r)?));
    }

    let root_len = r.read_len()?;
    let mut roots = Vec::with_capacity(root_len.min(4096));
    for _ in 0..root_len {
        let root_id = r.read_str()?.to_string();
        let mem_len = r.read_len()?;
        let mut member_stamps = Vec::with_capacity(mem_len.min(256));
        for _ in 0..mem_len {
            member_stamps.push((r.read_str()?.to_string(), read_sqlite_stamp(r)?));
        }
        let lineage_sig = r.read_u64()?;
        let max_timestamp_ms = r.read_i64()?;
        let min_ledger_last_seen_ms = r.read_opt_i64()?;
        let single_account_id = read_opt_interned(r, strings)?;
        let unpriced_len = r.read_len()?;
        let mut unpriced_models = Vec::with_capacity(unpriced_len.min(64));
        for _ in 0..unpriced_len {
            unpriced_models.push(read_interned(r, strings)?);
        }
        let root_days = read_compiled_days(r, strings)?;
        let range_totals = read_compiled_totals(r)?;
        let today_totals = read_opt_compiled_totals(r)?;
        let today_session = if r.read_bool()? {
            Some(read_session_summary(r, strings)?)
        } else {
            None
        };
        let codex_top_weekly = read_opt_compiled_totals(r)?;
        let platform_weekly = read_opt_compiled_totals(r)?;
        let account_weekly = read_opt_compiled_totals(r)?;
        let slice_len = r.read_len()?;
        let mut account_slices = Vec::with_capacity(slice_len.min(64));
        for _ in 0..slice_len {
            account_slices.push(CompiledAccountSlice {
                account_id: read_interned(r, strings)?,
                days: read_compiled_days(r, strings)?,
                range_totals: read_compiled_totals(r)?,
                today_totals: read_opt_compiled_totals(r)?,
                account_weekly: read_opt_compiled_totals(r)?,
            });
        }
        roots.push(Arc::new(CompiledAgyRoot {
            root_id,
            member_stamps,
            lineage_sig,
            max_timestamp_ms,
            min_ledger_last_seen_ms,
            single_account_id,
            unpriced_models,
            days: root_days,
            range_totals,
            today_totals,
            today_session,
            codex_top_weekly,
            platform_weekly,
            account_weekly,
            account_slices,
        }));
    }

    let hot_len = r.read_len()?;
    let mut hot_ledger = Vec::with_capacity(hot_len.min(65_536));
    let mut prev_key = Vec::<u8>::with_capacity(64);
    let mut prev_seen: i64 = 0;
    for _ in 0..hot_len {
        let common = r.read_len()?;
        if common > prev_key.len() {
            return None;
        }
        let suffix_len = r.read_len()?;
        if common.saturating_add(suffix_len) > MAX_STRING_BYTES {
            return None;
        }
        let suffix = r.read_bytes(suffix_len)?;
        prev_key.truncate(common);
        prev_key.extend_from_slice(suffix);
        let key = std::str::from_utf8(&prev_key).ok()?.to_string();
        let account_id = read_interned(r, strings)?;
        let last_seen_ms = if r.read_bool()? {
            let delta = r.read_i64()?;
            let ms = prev_seen.wrapping_add(delta);
            prev_seen = ms;
            Some(ms)
        } else {
            None
        };
        hot_ledger.push(HotLedgerEntry {
            key,
            account_id,
            last_seen_ms,
        });
    }

    Some(CompiledAgyCache {
        env_key,
        ledger_path,
        ledger_stamp,
        next_ledger_expiry_check_ms,
        static_used_account_ids,
        empty_dbs,
        roots,
        hot_ledger,
    })
}

fn write_titled_files(
    w: &mut BinWriter,
    strings: &mut StringInterner,
    files: &HashMap<String, CachedTitledFile>,
) {
    w.write_usize(files.len());
    for (path, entry) in files {
        w.write_str(path);
        write_file_stamp(w, entry.stamp);
        write_messages(w, strings, &entry.messages);
        w.write_opt_str(entry.title.as_deref());
    }
}

fn read_titled_files(
    r: &mut BinReader<'_>,
    strings: &[String],
) -> Option<HashMap<String, CachedTitledFile>> {
    let count = r.read_len()?;
    let mut map = HashMap::with_capacity(count.min(4096));
    for _ in 0..count {
        let path = r.read_str()?.to_string();
        let stamp = read_file_stamp(r)?;
        let messages = read_messages(r, strings)?;
        let title = r.read_opt_string()?;
        map.insert(
            path,
            CachedTitledFile {
                stamp,
                messages,
                title,
            },
        );
    }
    Some(map)
}

fn encode_cost_source(s: CostSource) -> u8 {
    match s {
        CostSource::Unknown => 0,
        CostSource::ProviderReported => 1,
        CostSource::Estimated => 2,
    }
}

fn decode_cost_source(v: u8) -> Option<CostSource> {
    match v {
        0 => Some(CostSource::Unknown),
        1 => Some(CostSource::ProviderReported),
        2 => Some(CostSource::Estimated),
        _ => None,
    }
}

fn encode_service_tier(t: ServiceTier) -> u8 {
    match t {
        ServiceTier::Unknown => 0,
        ServiceTier::Standard => 1,
        ServiceTier::Fast => 2,
        ServiceTier::Ultrafast => 3,
    }
}

fn decode_service_tier(v: u8) -> Option<ServiceTier> {
    match v {
        0 => Some(ServiceTier::Unknown),
        1 => Some(ServiceTier::Standard),
        2 => Some(ServiceTier::Fast),
        3 => Some(ServiceTier::Ultrafast),
        _ => None,
    }
}

fn encode_billing(b: Option<BillingBasis>) -> u8 {
    match b {
        None => 0,
        Some(BillingBasis::ChatGptIncluded) => 1,
        Some(BillingBasis::ChatGptCredits) => 2,
        Some(BillingBasis::Api) => 3,
    }
}

fn decode_billing(v: u8) -> Option<Option<BillingBasis>> {
    match v {
        0 => Some(None),
        1 => Some(Some(BillingBasis::ChatGptIncluded)),
        2 => Some(Some(BillingBasis::ChatGptCredits)),
        3 => Some(Some(BillingBasis::Api)),
        _ => None,
    }
}

fn write_messages(w: &mut BinWriter, strings: &mut StringInterner, messages: &[UnifiedMessage]) {
    w.write_usize(messages.len());
    let mut prev_dedup: &[u8] = &[];
    for m in messages {
        write_interned(w, strings, &m.client);
        write_interned(w, strings, &m.model_id);
        write_opt_interned(w, strings, m.reasoning_effort.as_deref());
        write_interned(w, strings, &m.provider_id);
        write_interned(w, strings, &m.session_id);
        write_opt_interned(w, strings, m.physical_session_id.as_deref());
        w.write_bool(m.is_subagent);
        write_opt_interned(w, strings, m.workspace_key.as_deref());
        write_opt_interned(w, strings, m.workspace_label.as_deref());
        write_opt_interned(w, strings, m.session_path.as_deref());
        w.write_i64(m.timestamp);
        write_interned(w, strings, &m.date);
        w.write_i64(m.tokens.input);
        w.write_i64(m.tokens.output);
        w.write_i64(m.tokens.cache_read);
        w.write_i64(m.tokens.cache_write);
        w.write_i64(m.tokens.reasoning);
        match &m.cache_write_breakdown {
            Some(cw) => {
                w.write_u8(1);
                w.write_i64(cw.five_minute);
                w.write_i64(cw.one_hour);
            }
            None => w.write_u8(0),
        }
        w.write_f64(m.cost);
        match &m.token_costs {
            Some(tc) => {
                w.write_u8(1);
                w.write_f64(tc.input);
                w.write_f64(tc.output);
                w.write_f64(tc.cache_read);
                w.write_f64(tc.cache_write);
                w.write_f64(tc.reasoning);
            }
            None => w.write_u8(0),
        }
        w.write_u8(encode_cost_source(m.cost_source));
        w.write_u8(encode_service_tier(m.service_tier));
        w.write_u8(encode_billing(m.billing));
        w.write_opt_i64(m.duration_ms);
        w.write_opt_i64(m.model_duration_ms);
        w.write_opt_i64(m.time_to_first_token_ms);
        w.write_opt_str(m.source_turn_id.as_deref());
        w.write_i64(i64::from(m.message_count));
        write_opt_interned(w, strings, m.agent.as_deref());
        match m.dedup_key.as_deref() {
            Some(key) => {
                w.write_u8(1);
                let kb = key.as_bytes();
                let common = prev_dedup
                    .iter()
                    .zip(kb.iter())
                    .take_while(|(a, b)| a == b)
                    .count();
                w.write_usize(common);
                let suffix = &kb[common..];
                w.write_usize(suffix.len());
                w.write_raw(suffix);
                prev_dedup = kb;
            }
            None => w.write_u8(0),
        }
        w.write_opt_str(m.content_preview.as_deref());
        w.write_opt_str(m.output_preview.as_deref());
        w.write_bool(m.is_turn_start);
        w.write_opt_i64(m.prompt_tokens);
        w.write_opt_i64(m.context_window);
        w.write_opt_i64(m.system_tokens);
        match &m.session_context {
            Some(ctx) => {
                w.write_u8(1);
                w.write_i64(ctx.prompt_tokens);
                w.write_opt_i64(ctx.context_window);
                w.write_opt_f64(ctx.percent);
                w.write_opt_i64(ctx.system_tokens);
                w.write_opt_i64(ctx.message_tokens);
            }
            None => w.write_u8(0),
        }
    }
}

fn read_messages(r: &mut BinReader<'_>, strings: &[String]) -> Option<Vec<UnifiedMessage>> {
    let count = r.read_len()?;
    let mut out = Vec::with_capacity(count.min(4096));
    let mut prev_dedup = Vec::<u8>::with_capacity(64);
    for _ in 0..count {
        let client = read_interned(r, strings)?;
        let model_id = read_interned(r, strings)?;
        let reasoning_effort = read_opt_interned(r, strings)?;
        let provider_id = read_interned(r, strings)?;
        let session_id = read_interned(r, strings)?;
        let physical_session_id = read_opt_interned(r, strings)?;
        let is_subagent = r.read_bool()?;
        let workspace_key = read_opt_interned(r, strings)?;
        let workspace_label = read_opt_interned(r, strings)?;
        let session_path = read_opt_interned(r, strings)?;
        let timestamp = r.read_i64()?;
        let date = read_interned(r, strings)?;
        let tokens = crate::usage::TokenBreakdown {
            input: r.read_i64()?,
            output: r.read_i64()?,
            cache_read: r.read_i64()?,
            cache_write: r.read_i64()?,
            reasoning: r.read_i64()?,
        };
        let cache_write_breakdown = if r.read_bool()? {
            Some(CacheWriteBreakdown {
                five_minute: r.read_i64()?,
                one_hour: r.read_i64()?,
            })
        } else {
            None
        };
        let cost = r.read_f64()?;
        let token_costs = if r.read_bool()? {
            Some(TokenCostBreakdown {
                input: r.read_f64()?,
                output: r.read_f64()?,
                cache_read: r.read_f64()?,
                cache_write: r.read_f64()?,
                reasoning: r.read_f64()?,
            })
        } else {
            None
        };
        let cost_source = decode_cost_source(r.read_u8()?)?;
        let service_tier = decode_service_tier(r.read_u8()?)?;
        let billing = decode_billing(r.read_u8()?)?;
        let duration_ms = r.read_opt_i64()?;
        let model_duration_ms = r.read_opt_i64()?;
        let time_to_first_token_ms = r.read_opt_i64()?;
        let source_turn_id = r.read_opt_string()?;
        let message_count = i32::try_from(r.read_i64()?).ok()?;
        let agent = read_opt_interned(r, strings)?;
        let dedup_key = if r.read_bool()? {
            let common = r.read_len()?;
            if common > prev_dedup.len() {
                return None;
            }
            let suffix_len = r.read_len()?;
            if common.saturating_add(suffix_len) > MAX_STRING_BYTES {
                return None;
            }
            let suffix = r.read_bytes(suffix_len)?;
            prev_dedup.truncate(common);
            prev_dedup.extend_from_slice(suffix);
            Some(std::str::from_utf8(&prev_dedup).ok()?.to_string())
        } else {
            None
        };
        let content_preview = r.read_opt_string()?;
        let output_preview = r.read_opt_string()?;
        let is_turn_start = r.read_bool()?;
        let prompt_tokens = r.read_opt_i64()?;
        let context_window = r.read_opt_i64()?;
        let system_tokens = r.read_opt_i64()?;
        let session_context = if r.read_bool()? {
            Some(ContextOccupancy {
                prompt_tokens: r.read_i64()?,
                context_window: r.read_opt_i64()?,
                percent: r.read_opt_f64()?,
                system_tokens: r.read_opt_i64()?,
                message_tokens: r.read_opt_i64()?,
            })
        } else {
            None
        };
        out.push(UnifiedMessage {
            client,
            model_id,
            reasoning_effort,
            provider_id,
            session_id,
            physical_session_id,
            is_subagent,
            workspace_key,
            workspace_label,
            session_path,
            timestamp,
            date,
            tokens,
            cache_write_breakdown,
            cost,
            token_costs,
            cost_source,
            service_tier,
            billing,
            duration_ms,
            model_duration_ms,
            time_to_first_token_ms,
            source_turn_id,
            message_count,
            agent,
            dedup_key,
            content_preview,
            output_preview,
            is_turn_start,
            prompt_tokens,
            context_window,
            system_tokens,
            session_context,
        });
    }
    Some(out)
}

/// Prefix-compressed + delta-encoded compact ledger writer.
/// Shrinks 4.9 MB JSON (~33k sorted keys) to ~330 KB and decodes in ~1ms.
fn write_compact_ledger(w: &mut BinWriter, ledger: &CompactLedger) {
    w.write_u64(u64::from(ledger.version));
    w.write_usize(ledger.orphan_last_seen_count);
    w.write_usize(ledger.account_ids.len());
    for id in &ledger.account_ids {
        w.write_str(id);
    }
    w.write_usize(ledger.entries.len());
    let mut prev_key: &[u8] = &[];
    let mut prev_seen: i64 = 0;
    for entry in &ledger.entries {
        let key_bytes = entry.key.as_bytes();
        let common = prev_key
            .iter()
            .zip(key_bytes.iter())
            .take_while(|(a, b)| a == b)
            .count();
        w.write_usize(common);
        let suffix = &key_bytes[common..];
        w.write_usize(suffix.len());
        w.write_raw(suffix);
        w.write_u64(u64::from(entry.account_idx));
        match entry.last_seen_ms {
            Some(ms) => {
                w.write_u8(1);
                w.write_i64(ms.wrapping_sub(prev_seen));
                prev_seen = ms;
            }
            None => w.write_u8(0),
        }
        prev_key = key_bytes;
    }
}

fn read_compact_ledger(r: &mut BinReader<'_>) -> Option<CompactLedger> {
    let version = u32::try_from(r.read_u64()?).ok()?;
    let orphan_last_seen_count = r.read_len()?;
    let acct_count = r.read_len()?;
    let mut account_ids = Vec::with_capacity(acct_count.min(1024));
    for _ in 0..acct_count {
        account_ids.push(r.read_str()?.to_string());
    }
    let entry_count = r.read_len()?;
    let mut entries = Vec::with_capacity(entry_count.min(262_144));
    let mut prev_key = Vec::<u8>::with_capacity(64);
    let mut prev_seen: i64 = 0;
    for _ in 0..entry_count {
        let common = r.read_len()?;
        if common > prev_key.len() {
            return None;
        }
        let suffix_len = r.read_len()?;
        if common.saturating_add(suffix_len) > MAX_STRING_BYTES {
            return None;
        }
        let suffix = r.read_bytes(suffix_len)?;
        prev_key.truncate(common);
        prev_key.extend_from_slice(suffix);
        let key = std::str::from_utf8(&prev_key).ok()?.to_string();
        let account_idx = u32::try_from(r.read_u64()?).ok()?;
        if (account_idx as usize) >= account_ids.len() {
            return None;
        }
        let last_seen_ms = if r.read_bool()? {
            let delta = r.read_i64()?;
            let ms = prev_seen.wrapping_add(delta);
            prev_seen = ms;
            Some(ms)
        } else {
            None
        };
        entries.push(CompactLedgerEntry {
            key,
            account_idx,
            last_seen_ms,
        });
    }
    Some(CompactLedger {
        version,
        account_ids,
        entries,
        orphan_last_seen_count,
    })
}

/// Streams a `CompactLedger` directly to JSON with byte-for-byte parity to
/// `serde_json::to_vec(&AntigravityMessageLedger)` without allocating a `BTreeMap`.
pub fn serialize_compact_ledger_json(ledger: &CompactLedger) -> Result<Vec<u8>, String> {
    use serde::ser::{Serialize, SerializeMap, Serializer};

    struct MessagesMap<'a>(&'a CompactLedger);
    impl Serialize for MessagesMap<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(self.0.entries.len()))?;
            for entry in &self.0.entries {
                let acct = self
                    .0
                    .account_ids
                    .get(entry.account_idx as usize)
                    .map(String::as_str)
                    .unwrap_or("");
                map.serialize_entry(&entry.key, acct)?;
            }
            map.end()
        }
    }

    struct LastSeenMap<'a>(&'a CompactLedger, usize);
    impl Serialize for LastSeenMap<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(self.1))?;
            for entry in &self.0.entries {
                if let Some(ms) = entry.last_seen_ms {
                    map.serialize_entry(&entry.key, &ms)?;
                }
            }
            map.end()
        }
    }

    struct LedgerEnvelope<'a> {
        ledger: &'a CompactLedger,
        last_seen_count: usize,
    }
    impl Serialize for LedgerEnvelope<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let field_count = if self.last_seen_count > 0 { 3 } else { 2 };
            let mut map = serializer.serialize_map(Some(field_count))?;
            map.serialize_entry("version", &self.ledger.version)?;
            map.serialize_entry("messages", &MessagesMap(self.ledger))?;
            if self.last_seen_count > 0 {
                map.serialize_entry("lastSeenMs", &LastSeenMap(self.ledger, self.last_seen_count))?;
            }
            map.end()
        }
    }

    let last_seen_count = ledger
        .entries
        .iter()
        .filter(|entry| entry.last_seen_ms.is_some())
        .count();
    serde_json::to_vec(&LedgerEnvelope {
        ledger,
        last_seen_count,
    })
    .map_err(|err| format!("could not encode antigravity ledger: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AntigravityMessageLedger;
    use std::collections::BTreeMap;

    #[test]
    fn compact_ledger_json_matches_btreemap_ledger_byte_for_byte() {
        let mut ledger = AntigravityMessageLedger {
            version: 1,
            messages: BTreeMap::new(),
            last_seen_ms: BTreeMap::new(),
        };
        ledger
            .messages
            .insert("antigravity:aaa:1".into(), "agy_1".into());
        ledger
            .messages
            .insert("antigravity:aaa:2".into(), "agy_2".into());
        ledger
            .messages
            .insert("antigravity:bbb:10".into(), "agy_1".into());
        ledger.last_seen_ms.insert("antigravity:aaa:1".into(), 1000);
        ledger.last_seen_ms.insert("antigravity:bbb:10".into(), 2000);

        let compact = CompactLedger::from_ledger(&ledger);
        let expected = serde_json::to_vec(&ledger).unwrap();
        let actual = serialize_compact_ledger_json(&compact).unwrap();
        assert_eq!(actual, expected);

        let mut cache = SnapshotCache {
            agy_ledger: Some(CachedLedgerFile {
                path: "ledger.json".into(),
                stamp: FileStamp {
                    len: 123,
                    mtime_secs: 456,
                    mtime_nanos: 789,
                },
                ledger: compact,
            }),
            dirty: true,
            ..SnapshotCache::default()
        };
        let encoded = cache.encode_full();
        let decoded = SnapshotCache::decode_full(&encoded).unwrap();
        let roundtrip = serialize_compact_ledger_json(&decoded.agy_ledger.unwrap().ledger).unwrap();
        assert_eq!(roundtrip, expected);
        cache.dirty = false;
    }

    #[test]
    fn sqlite_stamp_detects_non_reset_wal_commit_without_readonly_self_invalidation() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-wal-stamp-test-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("conv.db");
        let wal_path = append_path_suffix(&db_path, "-wal");
        let shm_path = append_path_suffix(&db_path, "-shm");

        // Writer keeps WAL open so `-wal` and `-shm` remain active.
        let writer = rusqlite::Connection::open(&db_path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE items (id INTEGER PRIMARY KEY, body TEXT);
                 INSERT INTO items VALUES (1, 'seed');",
            )
            .unwrap();
        // Grow WAL to multiple frames, then checkpoint PASSIVE without truncating
        // `-wal` so subsequent commits reuse preallocated frames inside the same
        // WAL file length.
        for i in 2..=10 {
            writer
                .execute(
                    "INSERT INTO items VALUES (?1, ?2)",
                    rusqlite::params![i, format!("payload-{i}-{}", "x".repeat(512))],
                )
                .unwrap();
        }
        writer
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
            .unwrap();
        // Start a fresh WAL generation (frame 1 written inside preallocated WAL).
        writer
            .execute("UPDATE items SET body = 'gen2-tx1' WHERE id = 1", [])
            .unwrap();

        let stamp_before_ro = SqliteStamp::from_path(&db_path).unwrap();
        assert!(stamp_before_ro.wal.is_some());
        assert!(shm_path.exists());
        let wal_len_before = stamp_before_ro.wal.unwrap().len;
        let wal_header_before = fs::read(&wal_path).unwrap()[..24].to_vec();

        // 1. Read-only SQLite open MUST NOT self-invalidate `SqliteStamp`.
        {
            let reader = rusqlite::Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            let count: i64 = reader
                .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 10);
        }
        let stamp_after_ro = SqliteStamp::from_path(&db_path).unwrap();
        assert_eq!(
            stamp_before_ro, stamp_after_ro,
            "read-only SQLite open must not self-invalidate SqliteStamp"
        );

        // 2. Second non-reset WAL commit reuses preallocated WAL frames:
        //    length and WAL header salt-1/salt-2 remain identical!
        writer
            .execute("UPDATE items SET body = 'gen2-tx2' WHERE id = 2", [])
            .unwrap();
        let wal_header_after = fs::read(&wal_path).unwrap()[..24].to_vec();
        assert_eq!(
            wal_header_before[16..24],
            wal_header_after[16..24],
            "non-reset mid-WAL commit must preserve salt-1/salt-2"
        );
        let wal_len_after = fs::metadata(&wal_path).unwrap().len();
        assert_eq!(
            wal_len_before, wal_len_after,
            "preallocated WAL reuse must keep file length unchanged"
        );

        // Even if mtime stays in the same NTFS 15.6ms tick, `wal_salt` fingerprint
        // from `-shm` WalIndexHdr must differ!
        let stamp_after_tx2 = SqliteStamp::from_path(&db_path).unwrap();
        assert_ne!(
            stamp_before_ro.wal_salt, stamp_after_tx2.wal_salt,
            "SqliteStamp must detect same-length non-reset mid-WAL commit via -shm WalIndexHdr"
        );

        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlite_stamp_wal_fallback_without_shm_detects_tail_mutation() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-wal-fallback-test-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("fake.db");
        let wal_path = append_path_suffix(&db_path, "-wal");

        fs::write(&db_path, vec![0u8; 64]).unwrap();
        let mut wal_bytes = vec![0x11u8; 8192];
        fs::write(&wal_path, &wal_bytes).unwrap();
        let fp1 = compute_wal_fingerprint(&db_path, &wal_path, wal_bytes.len() as u64);

        // Mutate tail frame while keeping length and salt bytes (16..24) identical.
        wal_bytes[8100] = 0x22;
        fs::write(&wal_path, &wal_bytes).unwrap();
        let fp2 = compute_wal_fingerprint(&db_path, &wal_path, wal_bytes.len() as u64);
        assert_ne!(
            fp1, fp2,
            "fallback WAL fingerprint must detect same-length, same-salt tail mutations"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_to_path_aborts_instead_of_truncating_unloaded_cold_or_ledger() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-cache-preserve-test-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let cache_path = dir.join("snapshot-cache.bin");

        // Build a cache containing non-empty Ledger and Cold sections.
        let mut ledger = AntigravityMessageLedger {
            version: 1,
            messages: BTreeMap::new(),
            last_seen_ms: BTreeMap::new(),
        };
        ledger
            .messages
            .insert("antigravity:root1:1".into(), "agy_1".into());
        let mut cache = SnapshotCache::default();
        cache.agy_ledger = Some(CachedLedgerFile {
            path: "ledger.json".into(),
            stamp: FileStamp {
                len: 10,
                mtime_secs: 100,
                mtime_nanos: 0,
            },
            ledger: CompactLedger::from_ledger(&ledger),
        });
        cache.antigravity.conversations.insert(
            "cold.db".into(),
            CachedAgyConversation {
                stamp: SqliteStamp::default(),
                db_workspace_key: None,
                messages: Vec::new(),
            },
        );
        cache.compiled_agy = Some(CompiledAgyCache {
            env_key: CompiledEnvKey {
                days: 30,
                today: NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
                tz: StatisticsTimeZone::Utc,
                codex_weekly_reset_ms: None,
                claude_weekly_reset_ms: None,
                grok_weekly_reset_ms: None,
                antigravity_weekly_reset_ms: None,
                pricing_sig: 1,
                profiles_sig: 2,
                openrouter_windows_sig: 3,
            },
            ledger_path: None,
            ledger_stamp: None,
            next_ledger_expiry_check_ms: None,
            static_used_account_ids: Vec::new(),
            empty_dbs: Vec::new(),
            roots: vec![Arc::new(CompiledAgyRoot {
                root_id: "root1".into(),
                member_stamps: vec![("cold.db".into(), SqliteStamp::default())],
                lineage_sig: 1,
                max_timestamp_ms: 0,
                min_ledger_last_seen_ms: None,
                single_account_id: None,
                unpriced_models: Vec::new(),
                days: Vec::new(),
                range_totals: CompiledTotalsAgg::default(),
                today_totals: None,
                today_session: None,
                codex_top_weekly: None,
                platform_weekly: None,
                account_weekly: None,
                account_slices: Vec::new(),
            })],
            hot_ledger: Vec::new(),
        });
        cache.dirty = true;
        cache.ledger_dirty = true;
        cache.cold_dirty = true;
        cache.save_to_path(&cache_path).unwrap();
        let original_bytes = fs::read(&cache_path).unwrap();

        // Reload hot-only: both ledger_loaded and cold_loaded are false.
        let mut reloaded = SnapshotCache::load_from_path(&cache_path).unwrap();
        assert!(!reloaded.ledger_loaded);
        assert!(!reloaded.cold_loaded);

        // Simulate backing file becoming unreadable / vanishing underneath.
        fs::remove_file(&cache_path).unwrap();
        reloaded.dirty = true;
        let err = reloaded.save_to_path(&cache_path);
        assert!(
            err.is_err(),
            "save_to_path must abort instead of writing empty unloaded Ledger/Cold sections"
        );
        assert!(
            !cache_path.exists(),
            "failed save must not leave truncated cache behind"
        );

        // Restore backing file and verify normal hot-only save preserves both sections.
        fs::write(&cache_path, &original_bytes).unwrap();
        reloaded.backing.as_mut().unwrap().stamp = FileStamp::from_path(&cache_path).unwrap();
        reloaded.save_to_path(&cache_path).unwrap();

        let mut verified = SnapshotCache::load_from_path(&cache_path).unwrap();
        assert!(verified.ensure_ledger_loaded());
        assert!(verified.ensure_cold_loaded());
        assert!(verified.agy_ledger.is_some());
        assert!(verified.antigravity.conversations.contains_key("cold.db"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_stamp_from_path_matches_std_metadata_exactly() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-stamp-match-test-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.bin");
        let mut handle = File::create(&file).unwrap();
        handle.write_all(b"hello-tokenbar-stamp").unwrap();
        handle.flush().unwrap();

        // Must observe live open-handle writes before close and match std metadata.
        let open_fast = FileStamp::from_path(&file).unwrap();
        let open_std = FileStamp::from_metadata(&fs::metadata(&file).unwrap()).unwrap();
        assert_eq!(open_fast.len, 20);
        assert_eq!(open_fast, open_std);

        handle.write_all(b"-more-bytes").unwrap();
        handle.flush().unwrap();
        let grown_fast = FileStamp::from_path(&file).unwrap();
        assert_eq!(grown_fast.len, 31);
        drop(handle);

        let closed_fast = FileStamp::from_path(&file).unwrap();
        let closed_std = FileStamp::from_metadata(&fs::metadata(&file).unwrap()).unwrap();
        assert_eq!(closed_fast, closed_std);
        assert!(FileStamp::from_path(&dir.join("missing.bin")).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
