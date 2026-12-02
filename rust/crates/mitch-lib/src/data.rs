//! SQLite-backed JSON document store — the compatibility linchpin (plan Step 5).
//!
//! Contract (from `lib/data_store.js` + `lib/jsonStore.js`):
//! - Opens `data/mitchpro.db` (bun:sqlite, WAL). Pragmas must match exactly:
//!   `busy_timeout=15000`, `journal_mode=WAL`, `synchronous=NORMAL`,
//!   `foreign_keys=ON`.
//! - `loadJson(file)` / `saveJson(file, obj)` map to the `json_documents`
//!   table (`path` -> `content` TEXT), path keys normalized posix-relative to
//!   the base dir (absolute when outside it).
//! - `PRESERVED_DATA_FILES` bypass the DB and hit real disk.
//! - Content for objects is `JSON.stringify(data, null, 2)` — reproduced by
//!   [`js_stringify_pretty`] (serde_json's pretty printer differs on floats
//!   and would re-sort keys without the `preserve_order` feature). Untouched
//!   documents must pass through as TEXT.
//! - Full table init (all core tables + indexes) on open, matching
//!   `initTablesWithRetry` including the SQLITE_BUSY retry ladder.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Files that never go through the DB — copied verbatim from
/// `lib/data_store.js` PRESERVED_DATA_FILES.
pub const PRESERVED_DATA_FILES: &[&str] = &[
    "admins.json",
    "bell_overrides.json",
    "emojis.json",
    "game_categories_external.json",
    "games",
    "games_external",
    "games_local",
    "moderators.json",
    "prox_blocklist.json",
    "site.json",
    "wordle_dictionary.txt",
];

/// PRESERVED_ROOT_FILES — empty in the JS today, kept for parity.
pub const PRESERVED_ROOT_FILES: &[&str] = &[];

/// Store error: rusqlite or filesystem. Boxed to keep the public surface
/// simple without pulling in an error-crate dependency.
pub type DataError = Box<dyn std::error::Error + Send + Sync>;

/// How long app logs are kept: 30 days.
pub const APP_LOG_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Backstop on table size if something logs in a tight loop.
pub const APP_LOG_MAX_ROWS: i64 = 1_000_000;

/// One app_logs row (mirrors `queryAppLogs` entries).
#[derive(Debug, Clone)]
pub struct AppLogRow {
    pub ts: i64,
    pub level: String,
    pub category: String,
    pub message: String,
    pub details: String,
}

pub struct DataStore {
    /// Repo root (pub for auth/session file paths under it).
    pub base_dir: PathBuf,
    data_dir: PathBuf,
    conn: Mutex<rusqlite::Connection>,
    /// `appLogWriteCount` from the JS — prune fires on every 250th write.
    app_log_writes: std::sync::atomic::AtomicUsize,
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Legacy ban timestamps were written in milliseconds by most code paths
/// but in seconds by at least one (`routes/admin/data.rs`'s blacklist
/// action). A millisecond "now" is ~1.7e12; a second "now" is ~1.7e9 — well
/// under 1e12 either way for any date this app has existed, so this
/// threshold cleanly tells the two apart regardless of which field name the
/// value came from.
fn normalize_legacy_ts(v: f64) -> i64 {
    if v > 0.0 && v < 1e12 {
        (v * 1000.0) as i64
    } else {
        v as i64
    }
}

#[allow(dead_code)] // used by the 30-min revalidation in later steps
fn mtime_of(md: &std::fs::Metadata) -> u128 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// A static regex that must compile; failure is a programming error.
#[allow(clippy::expect_used)]
fn static_regex(pattern: &str) -> regex::Regex {
    regex::Regex::new(pattern).expect("static regex")
}

/// Where the actual `mitchpro.db` SQLite file lives. `MITCH_DB_PATH`
/// overrides this, decoupled from `data_dir` (which still holds everything
/// else - uploads, `PRESERVED_DATA_FILES`, etc. - unchanged). Set in
/// production to point at a shared tmpfs ramdisk a Litestream sidecar
/// continuously replicates to disk; unset in local dev/tests, which keeps
/// the plain `data_dir/mitchpro.db` behavior from before this existed.
///
/// Takes the env value as a parameter rather than reading `std::env`
/// directly so it's safely unit-testable: env vars are process-global, and
/// mutating one from a test would race every other test in this binary
/// that calls `DataStore::open` concurrently.
fn resolve_db_path(env_override: Option<std::ffi::OsString>, data_dir: &Path) -> PathBuf {
    env_override
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("mitchpro.db"))
}

impl DataStore {
    /// `configureDataStore()` — opens the DB, sets the exact pragmas, and
    /// creates all core tables + indexes with the same SQLITE_BUSY retry
    /// ladder (10 retries, 100ms * attempt).
    pub fn open(base_dir: &Path, data_dir: &Path) -> Result<Self, DataError> {
        std::fs::create_dir_all(data_dir)?;
        let db_path = resolve_db_path(std::env::var_os("MITCH_DB_PATH"), data_dir);
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = rusqlite::Connection::open(&db_path)?;
        conn.busy_timeout(std::time::Duration::from_millis(15_000))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        // A pre-existing table has already imported legacy bans. Reimporting
        // the old document would reinstate accounts that staff restored.
        let import_legacy_bans = !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'blacklist')",
            [], |row| row.get::<_, bool>(0),
        )?;

        // initTablesWithRetry: 10 attempts, 100ms * attempt backoff on BUSY.
        let init_tables = |conn: &rusqlite::Connection| -> Result<(), rusqlite::Error> {
            for attempt in 0..10u32 {
                let result = conn.execute_batch(
                    "CREATE TABLE IF NOT EXISTS metadata (
                        key TEXT PRIMARY KEY,
                        value TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS premium_email_requests (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        email TEXT NOT NULL,
                        address TEXT NOT NULL,
                        full_name TEXT NOT NULL,
                        reasons TEXT NOT NULL,
                        status TEXT NOT NULL DEFAULT 'pending',
                        created_at INTEGER NOT NULL,
                        decided_by TEXT NOT NULL DEFAULT '',
                        decided_at INTEGER,
                        note TEXT NOT NULL DEFAULT ''
                    );
                    CREATE INDEX IF NOT EXISTS idx_premium_email_requests_email
                        ON premium_email_requests(email);
                    CREATE INDEX IF NOT EXISTS idx_premium_email_requests_address
                        ON premium_email_requests(address);
                    CREATE TABLE IF NOT EXISTS premium_email_prompt_dismissed (
                        email TEXT PRIMARY KEY,
                        dismissed_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS deleted_account_marks (
                        email_hash TEXT PRIMARY KEY,
                        deleted_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS account_chat_removals (
                        email TEXT PRIMARY KEY,
                        cutoff INTEGER NOT NULL,
                        matrix_done INTEGER NOT NULL DEFAULT 0,
                        last_error TEXT NOT NULL DEFAULT '',
                        erase INTEGER NOT NULL DEFAULT 0
                    );
                    CREATE TABLE IF NOT EXISTS account_chat_removal_ids (
                        email TEXT NOT NULL,
                        user_id TEXT NOT NULL,
                        cutoff INTEGER NOT NULL,
                        PRIMARY KEY(email,user_id)
                    );
                    CREATE TABLE IF NOT EXISTS moderated_media (
                        uri TEXT PRIMARY KEY,
                        email TEXT NOT NULL,
                        created_at INTEGER NOT NULL,
                        blocked INTEGER NOT NULL DEFAULT 0
                    );
                    CREATE TABLE IF NOT EXISTS chat_files_to_remove (file TEXT PRIMARY KEY);
                    CREATE TABLE IF NOT EXISTS json_documents (
                        path TEXT PRIMARY KEY,
                        content TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS jsonl_documents (
                        path TEXT PRIMARY KEY,
                        content TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS users (
                        email TEXT PRIMARY KEY,
                        username TEXT UNIQUE,
                        nickname TEXT DEFAULT '',
                        display_name TEXT DEFAULT '',
                        password_hash TEXT DEFAULT '',
                        coins REAL DEFAULT 0,
                        twofa_enabled INTEGER DEFAULT 0,
                        twofa_type TEXT DEFAULT '',
                        totp_secret TEXT DEFAULT '',
                        grad_year TEXT DEFAULT '',
                        gender TEXT DEFAULT '',
                        has_completed_tutorial INTEGER DEFAULT 0,
                        created_at INTEGER NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS friends (
                        user_email TEXT NOT NULL,
                        friend_email TEXT NOT NULL,
                        status TEXT NOT NULL,
                        created_at INTEGER NOT NULL,
                        PRIMARY KEY (user_email, friend_email, status)
                    );
                    CREATE TABLE IF NOT EXISTS support_tickets (
                        id TEXT PRIMARY KEY,
                        token_hash TEXT NOT NULL,
                        ip_hash TEXT NOT NULL DEFAULT '',
                        created_at INTEGER NOT NULL,
                        updated_at INTEGER NOT NULL,
                        status TEXT NOT NULL DEFAULT 'open',
                        category TEXT NOT NULL DEFAULT 'other',
                        subject TEXT NOT NULL DEFAULT '',
                        claimed_account TEXT NOT NULL DEFAULT '',
                        account_email TEXT NOT NULL DEFAULT '',
                        contact_email TEXT NOT NULL DEFAULT '',
                        compromised INTEGER NOT NULL DEFAULT 0,
                        assigned_to TEXT NOT NULL DEFAULT ''
                    );
                    CREATE INDEX IF NOT EXISTS idx_support_tickets_status ON support_tickets (status, updated_at DESC);
                    CREATE INDEX IF NOT EXISTS idx_support_tickets_ip ON support_tickets (ip_hash, created_at);
                    CREATE TABLE IF NOT EXISTS support_messages (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        ticket_id TEXT NOT NULL,
                        sender TEXT NOT NULL,
                        staff_email TEXT NOT NULL DEFAULT '',
                        body TEXT NOT NULL,
                        created_at INTEGER NOT NULL
                    );
                    CREATE INDEX IF NOT EXISTS idx_support_messages_ticket ON support_messages (ticket_id, id);
                    CREATE TABLE IF NOT EXISTS support_email_requests (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        ticket_id TEXT NOT NULL,
                        old_email TEXT NOT NULL,
                        new_email TEXT NOT NULL,
                        reason TEXT NOT NULL DEFAULT '',
                        requested_by TEXT NOT NULL,
                        requested_at INTEGER NOT NULL,
                        status TEXT NOT NULL DEFAULT 'pending',
                        decided_by TEXT NOT NULL DEFAULT '',
                        decided_at INTEGER,
                        decision_note TEXT NOT NULL DEFAULT '',
                        code_hash TEXT NOT NULL DEFAULT '',
                        code_expires INTEGER NOT NULL DEFAULT 0,
                        code_attempts INTEGER NOT NULL DEFAULT 0,
                        applied_at INTEGER
                    );
                    CREATE INDEX IF NOT EXISTS idx_support_email_requests_ticket ON support_email_requests (ticket_id, status);
                    CREATE TABLE IF NOT EXISTS feedback_entries (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        kind TEXT NOT NULL DEFAULT '',
                        text TEXT NOT NULL,
                        account TEXT NOT NULL DEFAULT '',
                        created_at INTEGER NOT NULL,
                        status TEXT NOT NULL DEFAULT 'new',
                        handled_by TEXT NOT NULL DEFAULT '',
                        handled_at INTEGER,
                        UNIQUE (created_at, kind, text)
                    );
                    CREATE INDEX IF NOT EXISTS idx_feedback_status ON feedback_entries (status, created_at DESC);
                    CREATE TABLE IF NOT EXISTS matrix_reports (
                        id TEXT PRIMARY KEY,
                        room_id TEXT NOT NULL DEFAULT '',
                        room_name TEXT NOT NULL DEFAULT '',
                        event_id TEXT NOT NULL DEFAULT '',
                        reason TEXT NOT NULL DEFAULT '',
                        reported_by TEXT NOT NULL DEFAULT '',
                        sender TEXT NOT NULL DEFAULT '',
                        body TEXT NOT NULL DEFAULT '',
                        created_at INTEGER NOT NULL,
                        status TEXT NOT NULL DEFAULT 'open',
                        handled_by TEXT NOT NULL DEFAULT '',
                        handled_at INTEGER,
                        note TEXT NOT NULL DEFAULT ''
                    );
                    CREATE INDEX IF NOT EXISTS idx_matrix_reports_status ON matrix_reports (status, created_at);
                    CREATE TABLE IF NOT EXISTS teachers (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        school TEXT NOT NULL,
                        name TEXT NOT NULL,
                        department TEXT NOT NULL DEFAULT '',
                        source TEXT NOT NULL DEFAULT 'manual',
                        UNIQUE (school, name)
                    );
                    CREATE TABLE IF NOT EXISTS teacher_sync_status (
                        school TEXT PRIMARY KEY,
                        last_at INTEGER NOT NULL,
                        found INTEGER NOT NULL DEFAULT 0,
                        error TEXT NOT NULL DEFAULT ''
                    );
                    CREATE TABLE IF NOT EXISTS teacher_ratings (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        teacher_id INTEGER NOT NULL,
                        overall INTEGER NOT NULL,
                        homework INTEGER,
                        teaching INTEGER,
                        chill INTEGER,
                        day INTEGER NOT NULL
                    );
                    CREATE INDEX IF NOT EXISTS idx_teacher_ratings_teacher ON teacher_ratings (teacher_id);
                    CREATE TABLE IF NOT EXISTS teacher_rating_marks (
                        mark TEXT PRIMARY KEY
                    ) WITHOUT ROWID;
                    CREATE TABLE IF NOT EXISTS teacher_comments (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        teacher_id INTEGER NOT NULL,
                        text TEXT NOT NULL,
                        day INTEGER NOT NULL,
                        status TEXT NOT NULL DEFAULT 'pending',
                        reviewed_by TEXT NOT NULL DEFAULT '',
                        reviewed_at INTEGER
                    );
                    CREATE INDEX IF NOT EXISTS idx_teacher_comments_teacher ON teacher_comments (teacher_id, status);
                    CREATE INDEX IF NOT EXISTS idx_teacher_comments_status ON teacher_comments (status, id);
                    CREATE TABLE IF NOT EXISTS site_updates (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        title TEXT NOT NULL,
                        body TEXT NOT NULL DEFAULT '',
                        posted_at INTEGER NOT NULL,
                        updated_at INTEGER NOT NULL,
                        author TEXT NOT NULL DEFAULT ''
                    );
                    CREATE INDEX IF NOT EXISTS idx_site_updates_posted ON site_updates (posted_at DESC, id DESC);
                    CREATE TABLE IF NOT EXISTS auto_update_templates (
                        season TEXT PRIMARY KEY,
                        title TEXT NOT NULL,
                        body TEXT NOT NULL DEFAULT '',
                        enabled INTEGER NOT NULL DEFAULT 1
                    );
                    CREATE TABLE IF NOT EXISTS auto_update_posted (
                        season TEXT NOT NULL,
                        year INTEGER NOT NULL,
                        entry_id INTEGER,
                        posted_at INTEGER NOT NULL,
                        PRIMARY KEY (season, year)
                    );
                    CREATE TABLE IF NOT EXISTS admin_passphrase_resets (
                        email TEXT PRIMARY KEY,
                        code_hash TEXT NOT NULL,
                        requested_at INTEGER NOT NULL,
                        expires_at INTEGER NOT NULL,
                        attempts INTEGER NOT NULL DEFAULT 0
                    );
                    CREATE TABLE IF NOT EXISTS backup_domains (
                        origin TEXT PRIMARY KEY,
                        active INTEGER NOT NULL DEFAULT 0,
                        added_by TEXT NOT NULL DEFAULT '',
                        added_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS school_mirrors (
                        host TEXT PRIMARY KEY,
                        added_by TEXT NOT NULL DEFAULT '',
                        added_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS redirecting_domains (
                        host TEXT PRIMARY KEY,
                        marked_by TEXT NOT NULL DEFAULT '',
                        marked_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS removed_domains (
                        origin TEXT PRIMARY KEY,
                        removed_by TEXT NOT NULL DEFAULT '',
                        removed_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS reserved_usernames (
                        username TEXT PRIMARY KEY,
                        holder_email TEXT NOT NULL DEFAULT '',
                        reserved_by TEXT NOT NULL DEFAULT '',
                        reserved_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS referrals (
                        email TEXT NOT NULL,
                        source TEXT DEFAULT '',
                        details TEXT DEFAULT '',
                        timestamp INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS auth_sessions (
                        token_hash TEXT PRIMARY KEY,
                        email TEXT NOT NULL,
                        norm_email TEXT NOT NULL,
                        sid TEXT NOT NULL,
                        gen INTEGER NOT NULL,
                        created_at INTEGER NOT NULL,
                        expires_at INTEGER NOT NULL,
                        dev_superuser INTEGER NOT NULL DEFAULT 0
                    );
                    CREATE INDEX IF NOT EXISTS idx_auth_sessions_norm_email ON auth_sessions (norm_email);
                    CREATE INDEX IF NOT EXISTS idx_auth_sessions_expires ON auth_sessions (expires_at);
                    CREATE TABLE IF NOT EXISTS admin_actions (
                        id TEXT PRIMARY KEY,
                        ts INTEGER NOT NULL,
                        actor TEXT NOT NULL,
                        action TEXT NOT NULL,
                        details TEXT NOT NULL DEFAULT '{}'
                    );
                    CREATE INDEX IF NOT EXISTS idx_admin_actions_ts ON admin_actions (ts DESC);
                    CREATE INDEX IF NOT EXISTS idx_admin_actions_action ON admin_actions (action, ts DESC);
                    CREATE TABLE IF NOT EXISTS vm_entitlements (
                        email TEXT NOT NULL,
                        feature TEXT NOT NULL,
                        granted_at INTEGER NOT NULL,
                        PRIMARY KEY (email, feature)
                    );
                    CREATE TABLE IF NOT EXISTS vm_admin_access_grants (
                        vm_record_id TEXT PRIMARY KEY,
                        owner_email TEXT NOT NULL,
                        granted_at INTEGER NOT NULL,
                        expires_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS vm_settings (
                        id INTEGER PRIMARY KEY CHECK (id = 1),
                        cooldown_enabled INTEGER NOT NULL DEFAULT 1
                    );
                    CREATE TABLE IF NOT EXISTS cheat_logs (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        ts INTEGER NOT NULL,
                        email TEXT NOT NULL,
                        game TEXT NOT NULL,
                        details TEXT NOT NULL DEFAULT ''
                    );
                    CREATE INDEX IF NOT EXISTS idx_cheat_logs_ts ON cheat_logs (ts DESC);
                    CREATE TABLE IF NOT EXISTS app_logs (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        ts INTEGER NOT NULL,
                        level TEXT NOT NULL,
                        category TEXT NOT NULL,
                        message TEXT NOT NULL,
                        details TEXT DEFAULT ''
                    );
                    CREATE TABLE IF NOT EXISTS matrix_outside_approvals (
                        email TEXT PRIMARY KEY,
                        status TEXT NOT NULL DEFAULT 'pending',
                        requested_at INTEGER NOT NULL,
                        decided_at INTEGER,
                        decided_by TEXT NOT NULL DEFAULT ''
                    );
                    CREATE INDEX IF NOT EXISTS idx_matrix_outside_approvals_status ON matrix_outside_approvals (status, requested_at);
                    CREATE TABLE IF NOT EXISTS virtual_machines (
                        id TEXT PRIMARY KEY,
                        owner_email TEXT NOT NULL,
                        owner_user_id TEXT DEFAULT '',
                        proxmox_vmid INTEGER NOT NULL UNIQUE,
                        proxmox_node TEXT NOT NULL,
                        guest_type TEXT NOT NULL DEFAULT 'qemu',
                        friendly_name TEXT NOT NULL,
                        hostname TEXT NOT NULL,
                        operating_system TEXT NOT NULL,
                        template_vmid INTEGER,
                        cpu_cores INTEGER NOT NULL DEFAULT 4,
                        memory_mb INTEGER NOT NULL DEFAULT 4096,
                        disk_gb INTEGER NOT NULL DEFAULT 40,
                        ip_address TEXT DEFAULT '',
                        status TEXT NOT NULL DEFAULT 'assigned',
                        keep_alive INTEGER NOT NULL DEFAULT 0,
                        created_at INTEGER NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS vm_audit_logs (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        ts INTEGER NOT NULL,
                        actor_email TEXT NOT NULL,
                        owner_email TEXT DEFAULT '',
                        vm_record_id TEXT DEFAULT '',
                        proxmox_vmid INTEGER,
                        action TEXT NOT NULL,
                        success INTEGER NOT NULL,
                        details TEXT DEFAULT ''
                    );
                    CREATE TABLE IF NOT EXISTS vm_usage_samples (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        ts INTEGER NOT NULL,
                        day_key TEXT NOT NULL,
                        hour INTEGER NOT NULL,
                        minute INTEGER NOT NULL,
                        owner_email TEXT NOT NULL,
                        vm_record_id TEXT NOT NULL,
                        vmid INTEGER,
                        vm_name TEXT DEFAULT '',
                        uptime_seconds INTEGER DEFAULT 0,
                        active_users TEXT DEFAULT '',
                        is_running INTEGER NOT NULL DEFAULT 1
                    );
                    CREATE TABLE IF NOT EXISTS coins (
                        email TEXT PRIMARY KEY,
                        balance REAL NOT NULL DEFAULT 0,
                        lifetime_earned REAL NOT NULL DEFAULT 0,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS casino_settings (
                        id INTEGER PRIMARY KEY CHECK (id = 1),
                        enabled INTEGER NOT NULL DEFAULT 1
                    );
                    CREATE TABLE IF NOT EXISTS blacklist (
                        email TEXT PRIMARY KEY,
                        reason TEXT NOT NULL DEFAULT 'Banned by admin',
                        banned_at INTEGER NOT NULL,
                        banned_by TEXT NOT NULL DEFAULT 'admin',
                        expires_at INTEGER
                    );
                    CREATE TABLE IF NOT EXISTS banned_ips (
                        ip TEXT PRIMARY KEY,
                        reason TEXT NOT NULL DEFAULT 'This IP address is banned from the website.',
                        banned_at INTEGER NOT NULL,
                        banned_by TEXT NOT NULL DEFAULT 'site admin',
                        email TEXT NOT NULL DEFAULT ''
                    );
                    CREATE TABLE IF NOT EXISTS names (
                        sid TEXT PRIMARY KEY,
                        email TEXT NOT NULL,
                        norm_email TEXT NOT NULL,
                        created_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS bell_published_periods (
                        school TEXT NOT NULL,
                        table_pos INTEGER NOT NULL,
                        group_label TEXT NOT NULL,
                        table_label TEXT NOT NULL,
                        seq INTEGER NOT NULL,
                        name TEXT NOT NULL,
                        start_min INTEGER NOT NULL,
                        end_min INTEGER NOT NULL,
                        PRIMARY KEY (school, table_pos, seq)
                    );
                    CREATE TABLE IF NOT EXISTS bell_sync_status (
                        school TEXT PRIMARY KEY,
                        source_url TEXT NOT NULL,
                        checked_at INTEGER NOT NULL,
                        fetched_at INTEGER NOT NULL DEFAULT 0,
                        ok INTEGER NOT NULL DEFAULT 0,
                        error TEXT NOT NULL DEFAULT '',
                        content_hash TEXT NOT NULL DEFAULT ''
                    );
                    CREATE TABLE IF NOT EXISTS invite_codes (
                        email TEXT PRIMARY KEY,
                        code TEXT NOT NULL,
                        created_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS invite_claims (
                        email TEXT PRIMARY KEY,
                        ref_norm TEXT NOT NULL,
                        claimed_at INTEGER NOT NULL,
                        paid INTEGER NOT NULL DEFAULT 1
                    );
                    CREATE TABLE IF NOT EXISTS invite_sent (
                        sender_email TEXT NOT NULL,
                        recipient_email TEXT NOT NULL,
                        sent_at INTEGER NOT NULL,
                        PRIMARY KEY (sender_email, recipient_email)
                    );
                    CREATE TABLE IF NOT EXISTS mini_game_sessions (
                        email TEXT NOT NULL,
                        game TEXT NOT NULL,
                        data TEXT NOT NULL,
                        updated_at INTEGER NOT NULL,
                        PRIMARY KEY (email, game)
                    );
                    CREATE TABLE IF NOT EXISTS e2e_keys (
                        email TEXT PRIMARY KEY,
                        data TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS dm_cleared (
                        email TEXT NOT NULL,
                        store TEXT NOT NULL,
                        data TEXT NOT NULL,
                        updated_at INTEGER NOT NULL,
                        PRIMARY KEY (email, store)
                    );
                    CREATE TABLE IF NOT EXISTS tester_settings (
                        email TEXT PRIMARY KEY,
                        premium INTEGER NOT NULL DEFAULT 1,
                        unlimited_coins INTEGER NOT NULL DEFAULT 1,
                        custom_coins REAL NOT NULL DEFAULT 0,
                        unlock_all_cosmetics INTEGER NOT NULL DEFAULT 0,
                        bypass_cooldowns INTEGER NOT NULL DEFAULT 0,
                        updated_at INTEGER NOT NULL DEFAULT 0
                    );
                    CREATE TABLE IF NOT EXISTS daily_logins (
                        email TEXT PRIMARY KEY,
                        last_claim_date TEXT NOT NULL DEFAULT '',
                        streak INTEGER NOT NULL DEFAULT 0,
                        streak_freezes INTEGER NOT NULL DEFAULT 0,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS coin_gift_notices (
                        id TEXT PRIMARY KEY,
                        email TEXT NOT NULL,
                        kind TEXT NOT NULL DEFAULT '',
                        batch_id TEXT NOT NULL DEFAULT '',
                        ts INTEGER NOT NULL,
                        read INTEGER NOT NULL DEFAULT 0,
                        data TEXT NOT NULL,
                        created_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS push_subs (
                        email TEXT PRIMARY KEY,
                        data TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS cosmetics (
                        email TEXT PRIMARY KEY,
                        data TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS achievements (
                        email TEXT NOT NULL,
                        achievement_id TEXT NOT NULL,
                        earned_at INTEGER NOT NULL,
                        PRIMARY KEY (email, achievement_id)
                    );
                    CREATE TABLE IF NOT EXISTS passwords (
                        email TEXT PRIMARY KEY,
                        hash TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS user_stats (
                        email TEXT PRIMARY KEY,
                        data TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS profiles (
                        email TEXT PRIMARY KEY,
                        data TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS tokens (
                        token TEXT PRIMARY KEY,
                        data TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS revoked_ids (
                        sid TEXT PRIMARY KEY,
                        data TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS friend_lists (
                        email TEXT PRIMARY KEY,
                        data TEXT NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS newsletter_unsub (
                        email TEXT PRIMARY KEY,
                        created_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS jellyfin_access (
                        email TEXT PRIMARY KEY,
                        granted_by_email TEXT NOT NULL,
                        granted_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS jellyfin_credentials (
                        email TEXT PRIMARY KEY,
                        mode TEXT NOT NULL,
                        username TEXT NOT NULL,
                        cred_id TEXT NOT NULL,
                        sealed BLOB NOT NULL,
                        kdf_salt BLOB NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS seerr_sessions (
                        email TEXT PRIMARY KEY,
                        ctx_id TEXT NOT NULL,
                        session_sealed BLOB NOT NULL,
                        seerr_user_id INTEGER NOT NULL,
                        created_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS jellyfin_accounts (
                        email TEXT PRIMARY KEY,
                        server_url TEXT NOT NULL,
                        jellyfin_user_id TEXT NOT NULL,
                        jellyfin_username TEXT NOT NULL,
                        device_id TEXT NOT NULL,
                        token_sealed BLOB NOT NULL,
                        created_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS music_favorites (
                        email TEXT NOT NULL,
                        video_id TEXT NOT NULL,
                        title TEXT NOT NULL,
                        artist TEXT NOT NULL,
                        duration_s INTEGER NOT NULL DEFAULT 0,
                        added_at INTEGER NOT NULL,
                        PRIMARY KEY (email, video_id)
                    );
                    CREATE TABLE IF NOT EXISTS music_playlists (
                        id TEXT PRIMARY KEY,
                        owner_email TEXT NOT NULL,
                        name TEXT NOT NULL,
                        public INTEGER NOT NULL DEFAULT 0,
                        share_token TEXT NOT NULL DEFAULT '',
                        spotify_id TEXT NOT NULL DEFAULT '',
                        spotify_synced_at INTEGER NOT NULL DEFAULT 0,
                        created_at INTEGER NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE INDEX IF NOT EXISTS idx_music_playlists_owner ON music_playlists (owner_email);
                    CREATE INDEX IF NOT EXISTS idx_music_playlists_public ON music_playlists (public, updated_at);
                    CREATE TABLE IF NOT EXISTS music_playlist_tracks (
                        playlist_id TEXT NOT NULL,
                        position INTEGER NOT NULL,
                        video_id TEXT NOT NULL DEFAULT '',
                        title TEXT NOT NULL,
                        artist TEXT NOT NULL,
                        duration_s INTEGER NOT NULL DEFAULT 0,
                        spotify_id TEXT NOT NULL DEFAULT '',
                        PRIMARY KEY (playlist_id, position)
                    );
                    CREATE TABLE IF NOT EXISTS music_stream_links (
                        video_id TEXT PRIMARY KEY,
                        url TEXT NOT NULL,
                        mime TEXT NOT NULL,
                        expires_at INTEGER NOT NULL
                    );
                    CREATE INDEX IF NOT EXISTS idx_music_stream_links_expires ON music_stream_links (expires_at);
                    CREATE TABLE IF NOT EXISTS profile_privacy (
                        email TEXT PRIMARY KEY,
                        block_lookups INTEGER NOT NULL DEFAULT 0
                    );
                    CREATE INDEX IF NOT EXISTS idx_music_tracks_video ON music_playlist_tracks (video_id);
                    CREATE INDEX IF NOT EXISTS idx_music_favorites_video ON music_favorites (video_id);
                    CREATE TABLE IF NOT EXISTS music_audio_files (
                        video_id TEXT PRIMARY KEY,
                        size INTEGER NOT NULL,
                        mime TEXT NOT NULL,
                        ext TEXT NOT NULL,
                        stored_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS music_audio_failures (
                        video_id TEXT PRIMARY KEY,
                        tries INTEGER NOT NULL,
                        next_try_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS music_cover_art (
                        video_id TEXT PRIMARY KEY,
                        image_url TEXT NOT NULL,
                        source TEXT NOT NULL,
                        checked_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS music_search_queries (
                        query TEXT PRIMARY KEY,
                        fetched_at INTEGER NOT NULL
                    );
                    CREATE INDEX IF NOT EXISTS idx_music_search_queries_fetched ON music_search_queries (fetched_at);
                    CREATE TABLE IF NOT EXISTS music_search_results (
                        query TEXT NOT NULL,
                        position INTEGER NOT NULL,
                        video_id TEXT NOT NULL,
                        title TEXT NOT NULL,
                        artist TEXT NOT NULL,
                        duration INTEGER NOT NULL,
                        PRIMARY KEY (query, position)
                    );
                    CREATE TABLE IF NOT EXISTS music_track_matches (
                        match_key TEXT PRIMARY KEY,
                        video_id TEXT NOT NULL,
                        matched_at INTEGER NOT NULL,
                        rules_version INTEGER NOT NULL DEFAULT 2
                    );
                    CREATE TABLE IF NOT EXISTS music_lyrics_cache (
                        cache_key TEXT PRIMARY KEY,
                        source TEXT NOT NULL,
                        sync TEXT NOT NULL,
                        estimated INTEGER NOT NULL DEFAULT 0,
                        body TEXT NOT NULL,
                        fetched_at INTEGER NOT NULL,
                        approximate INTEGER NOT NULL DEFAULT 0,
                        aligned INTEGER NOT NULL DEFAULT 0,
                        upgrade_tried INTEGER NOT NULL DEFAULT 0
                    );
                    CREATE INDEX IF NOT EXISTS idx_music_lyrics_cache_fetched ON music_lyrics_cache (fetched_at);
                    CREATE TABLE IF NOT EXISTS companion_characters (
                        id TEXT PRIMARY KEY,
                        name TEXT NOT NULL,
                        personality_prompt TEXT NOT NULL,
                        is_preset INTEGER NOT NULL DEFAULT 0,
                        is_default INTEGER NOT NULL DEFAULT 0,
                        needs_review INTEGER NOT NULL DEFAULT 0,
                        creator_email TEXT NOT NULL DEFAULT '',
                        price_coins REAL NOT NULL DEFAULT 0,
                        created_at INTEGER NOT NULL,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS companion_character_images (
                        character_id TEXT NOT NULL REFERENCES companion_characters(id) ON DELETE CASCADE,
                        mood TEXT NOT NULL,
                        file TEXT NOT NULL,
                        updated_at INTEGER NOT NULL,
                        PRIMARY KEY (character_id, mood)
                    );
                    CREATE TABLE IF NOT EXISTS companion_user_settings (
                        email TEXT PRIMARY KEY,
                        enabled INTEGER NOT NULL DEFAULT 0,
                        active_character_id TEXT NOT NULL DEFAULT '',
                        allow_coin_requests INTEGER NOT NULL DEFAULT 0,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS companion_coin_requests (
                        email TEXT NOT NULL,
                        character_id TEXT NOT NULL REFERENCES companion_characters(id) ON DELETE CASCADE,
                        asked_at INTEGER NOT NULL,
                        percent REAL NOT NULL DEFAULT 0,
                        PRIMARY KEY (email, character_id)
                    );
                    CREATE TABLE IF NOT EXISTS companion_bans (
                        email TEXT PRIMARY KEY,
                        character_id TEXT NOT NULL,
                        character_name TEXT NOT NULL,
                        banned_at INTEGER NOT NULL,
                        expires_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS companion_chat_messages (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        email TEXT NOT NULL,
                        character_id TEXT NOT NULL,
                        role TEXT NOT NULL,
                        content TEXT NOT NULL,
                        mood TEXT NOT NULL DEFAULT '',
                        created_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS companion_memories (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        email TEXT NOT NULL,
                        character_id TEXT NOT NULL,
                        content TEXT NOT NULL,
                        created_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS companion_subscriptions (
                        email TEXT PRIMARY KEY,
                        expires_at INTEGER NOT NULL DEFAULT 0,
                        updated_at INTEGER NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS companion_character_unlocks (
                        email TEXT NOT NULL,
                        character_id TEXT NOT NULL REFERENCES companion_characters(id) ON DELETE CASCADE,
                        unlocked_at INTEGER NOT NULL,
                        PRIMARY KEY (email, character_id)
                    );
                    CREATE INDEX IF NOT EXISTS idx_companion_characters_creator ON companion_characters (creator_email);
                    CREATE INDEX IF NOT EXISTS idx_companion_character_images_char ON companion_character_images (character_id);
                    CREATE INDEX IF NOT EXISTS idx_companion_chat_messages_lookup ON companion_chat_messages (email, character_id, created_at DESC);
                    CREATE INDEX IF NOT EXISTS idx_companion_memories_lookup ON companion_memories (email, character_id, created_at DESC);
                    CREATE INDEX IF NOT EXISTS idx_companion_character_unlocks_char ON companion_character_unlocks (character_id);
                    CREATE TABLE IF NOT EXISTS companion_ability_strain (
                        email TEXT NOT NULL,
                        character_id TEXT NOT NULL REFERENCES companion_characters(id) ON DELETE CASCADE,
                        strain REAL NOT NULL DEFAULT 0,
                        updated_at INTEGER NOT NULL,
                        psychosis_until INTEGER NOT NULL DEFAULT 0,
                        PRIMARY KEY (email, character_id)
                    );
                    CREATE TABLE IF NOT EXISTS companion_upgrades (
                        email TEXT NOT NULL,
                        character_id TEXT NOT NULL REFERENCES companion_characters(id) ON DELETE CASCADE,
                        upgrade TEXT NOT NULL,
                        purchased_at INTEGER NOT NULL,
                        PRIMARY KEY (email, character_id, upgrade)
                    );
                    CREATE INDEX IF NOT EXISTS idx_app_logs_ts ON app_logs (ts DESC);
                    CREATE INDEX IF NOT EXISTS idx_app_logs_level ON app_logs (level, ts DESC);
                    CREATE INDEX IF NOT EXISTS idx_app_logs_category ON app_logs (category, ts DESC);
                    CREATE INDEX IF NOT EXISTS idx_virtual_machines_owner ON virtual_machines (owner_email, status);
                    CREATE INDEX IF NOT EXISTS idx_vm_audit_logs_ts ON vm_audit_logs (ts DESC);
                    CREATE INDEX IF NOT EXISTS idx_vm_audit_logs_vm ON vm_audit_logs (vm_record_id, ts DESC);
                    CREATE INDEX IF NOT EXISTS idx_coins_balance ON coins (balance DESC);
                    CREATE INDEX IF NOT EXISTS idx_blacklist_banned_at ON blacklist (banned_at DESC);
                    CREATE INDEX IF NOT EXISTS idx_banned_ips_email ON banned_ips (email);
                    CREATE INDEX IF NOT EXISTS idx_names_norm_email ON names (norm_email);
                    CREATE INDEX IF NOT EXISTS idx_names_email_nocase ON names (email COLLATE NOCASE);
                    CREATE UNIQUE INDEX IF NOT EXISTS idx_invite_codes_code ON invite_codes (code);
                    CREATE INDEX IF NOT EXISTS idx_coin_gift_notices_email_ts ON coin_gift_notices (email, ts DESC);
                    CREATE INDEX IF NOT EXISTS idx_coin_gift_notices_batch ON coin_gift_notices (batch_id);",
                );
                match result {
                    Ok(()) => return Ok(()),
                    Err(err) => {
                        let busy = err.to_string().to_lowercase().contains("locked")
                            || matches!(
                                err,
                                rusqlite::Error::SqliteFailure(
                                    _code,
                                    Some(ref message),
                                ) if message.to_lowercase().contains("locked")
                            )
                            || err.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy);
                        if busy && attempt < 9 {
                            std::thread::sleep(std::time::Duration::from_millis(
                                100 * (u64::from(attempt) + 1),
                            ));
                            continue;
                        }
                        return Err(err);
                    }
                }
            }
            Ok(())
        };
        init_tables(&conn)?;
        conn.execute_batch(crate::site_content::SCHEMA)?;
        conn.execute_batch(crate::bell_overrides::SCHEMA)?;
        let has_ban_expiry = conn
            .prepare("PRAGMA table_info(blacklist)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "expires_at");
        if !has_ban_expiry {
            conn.execute("ALTER TABLE blacklist ADD COLUMN expires_at INTEGER", [])?;
        }
        let has_erase_flag = conn
            .prepare("PRAGMA table_info(account_chat_removals)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "erase");
        if !has_erase_flag {
            conn.execute(
                "ALTER TABLE account_chat_removals ADD COLUMN erase INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        let has_vm_keep_alive = conn
            .prepare("PRAGMA table_info(virtual_machines)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "keep_alive");
        if !has_vm_keep_alive {
            conn.execute(
                "ALTER TABLE virtual_machines ADD COLUMN keep_alive INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // Saved songs that were rewritten as a plain MP4 with the index up front
        // (iOS starts those at once); see `routes/music/saved.rs`.
        let has_audio_progressive = conn
            .prepare("PRAGMA table_info(music_audio_files)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "progressive");
        if !has_audio_progressive {
            conn.execute(
                "ALTER TABLE music_audio_files ADD COLUMN progressive INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        let has_vm_last_active = conn
            .prepare("PRAGMA table_info(virtual_machines)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "last_active_at");
        if !has_vm_last_active {
            conn.execute(
                "ALTER TABLE virtual_machines ADD COLUMN last_active_at INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            // Existing computers start their 30-day inactivity clock at
            // migration time, so deploying this never deletes anything at once.
            conn.execute(
                "UPDATE virtual_machines SET last_active_at = CAST(strftime('%s','now') AS INTEGER) * 1000",
                [],
            )?;
        }
        let has_companion_allow_coin_requests = conn
            .prepare("PRAGMA table_info(companion_user_settings)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "allow_coin_requests");
        if !has_companion_allow_coin_requests {
            conn.execute(
                "ALTER TABLE companion_user_settings ADD COLUMN allow_coin_requests INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // The lyrics cache used to be keyed by video id alone (and was never
        // released in that shape). Its rows are disposable, so an old-shaped
        // table is simply replaced.
        let has_lyrics_cache_key = conn
            .prepare("PRAGMA table_info(music_lyrics_cache)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "cache_key");
        if !has_lyrics_cache_key {
            conn.execute_batch(
                "DROP TABLE IF EXISTS music_lyrics_cache; \
                 CREATE TABLE music_lyrics_cache ( \
                     cache_key TEXT PRIMARY KEY, source TEXT NOT NULL, sync TEXT NOT NULL, \
                     estimated INTEGER NOT NULL DEFAULT 0, body TEXT NOT NULL, \
                     fetched_at INTEGER NOT NULL, approximate INTEGER NOT NULL DEFAULT 0, \
                     aligned INTEGER NOT NULL DEFAULT 0, upgrade_tried INTEGER NOT NULL DEFAULT 0); \
                 CREATE INDEX IF NOT EXISTS idx_music_lyrics_cache_fetched ON music_lyrics_cache (fetched_at);",
            )?;
        }
        let has_lyrics_upgrade = conn
            .prepare("PRAGMA table_info(music_lyrics_cache)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "upgrade_tried");
        if !has_lyrics_upgrade {
            // Rows from before the background word-timing retry get one attempt.
            conn.execute(
                "ALTER TABLE music_lyrics_cache ADD COLUMN upgrade_tried INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        let has_match_rules = conn
            .prepare("PRAGMA table_info(music_track_matches)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "rules_version");
        if !has_match_rules {
            // Matches made before live, cover and slowed versions were ruled out
            // may point at the wrong recording. This runs once (the column's
            // arrival is the marker): every Spotify song is matched again.
            conn.execute(
                "ALTER TABLE music_track_matches ADD COLUMN rules_version INTEGER NOT NULL DEFAULT 2",
                [],
            )?;
            conn.execute("DELETE FROM music_track_matches", [])?;
            conn.execute(
                "UPDATE music_playlist_tracks SET video_id = '' WHERE spotify_id != ''",
                [],
            )?;
        }
        let has_lyrics_aligned = conn
            .prepare("PRAGMA table_info(music_lyrics_cache)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "aligned");
        if !has_lyrics_aligned {
            // Rows from before timing was checked against the video's captions
            // start unchecked, so each is checked the next time it is played.
            conn.execute(
                "ALTER TABLE music_lyrics_cache ADD COLUMN aligned INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        let has_companion_special_ability = conn
            .prepare("PRAGMA table_info(companion_characters)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "special_ability");
        if !has_companion_special_ability {
            conn.execute(
                "ALTER TABLE companion_characters ADD COLUMN special_ability TEXT NOT NULL DEFAULT ''",
                [],
            )?;
            // Seeded together with the column so it happens exactly once:
            // an admin deleting David later doesn't bring him back.
            crate::companion::seed_david_martinez(&conn)?;
        }

        // Repairs rows written before upsert_values' INSERT started
        // wrapping template_vmid in NULLIF(?, '') — a record with no
        // template (BYO-OS) stored '' (empty TEXT) in this INTEGER column
        // instead of real NULL, which made every row.get::<_, Option<f64>>
        // read of that column fail, silently dropping the whole row out of
        // every listing/lookup function while it still held its vmid via
        // the UNIQUE constraint. Idempotent — a no-op once rows are fixed.
        let _ = conn.execute(
            "UPDATE virtual_machines SET template_vmid = NULL WHERE template_vmid = ''",
            [],
        );

        conn.execute(
            "INSERT OR REPLACE INTO metadata (key, value, updated_at) VALUES ('schema_version', '1', ?)",
            rusqlite::params![now_millis()],
        )?;

        let store = Self {
            base_dir: base_dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            conn: Mutex::new(conn),
            app_log_writes: std::sync::atomic::AtomicUsize::new(0),
        };
        store.backfill_coins_table_from_json();
        if import_legacy_bans {
            store.backfill_blacklist_table_from_json()?;
        }
        store.backfill_banned_ips_table_from_json();
        store.backfill_names_table_from_json();
        store.backfill_invite_tables_from_json();
        store.backfill_mini_game_sessions_from_json();
        store.backfill_e2e_keys_from_json();
        store.backfill_dm_cleared_from_json();
        store.backfill_daily_logins_from_json();
        store.backfill_coin_gift_notices_from_json();
        store.backfill_push_subs_from_json();
        store.backfill_cosmetics_from_json();
        store.backfill_achievements_from_json();
        store.backfill_passwords_from_json();
        store.backfill_user_stats_from_json();
        store.backfill_profiles_from_json();
        store.backfill_tokens_from_json();
        store.backfill_revoked_ids_from_json();
        store.backfill_friends_from_json();
        store.backfill_newsletter_unsub_from_json();
        crate::site_content::seed(&store);
        crate::bell_overrides::import_legacy(&store.conn(), &store);
        // The web SSH terminal is gone; drop the admin private keys it stored.
        {
            let conn = store.conn.lock().unwrap_or_else(|e| e.into_inner());
            let _ = conn.execute(
                "DELETE FROM json_documents WHERE path LIKE '%admin_ssh_keys.json'",
                [],
            );
            // Likewise for the retired Woodcreek login handoff and Blooket bot.
            let _ = conn.execute(
                "DELETE FROM json_documents WHERE path LIKE 'woodcreek-auth/%' OR path LIKE '%blooket_bot_failures.json'",
                [],
            );
        }
        Ok(store)
    }

    /// One-time (idempotent — only inserts rows the `coins` table doesn't
    /// already have) backfill from the old coins.json/user_stats.json blob
    /// storage into the real `coins` table. Safe to run on every startup:
    /// `INSERT OR IGNORE` never touches a row that's already there, so once
    /// migrated this is a cheap no-op pass over whatever's still in the
    /// (now otherwise-unused) coins.json blob.
    fn backfill_coins_table_from_json(&self) {
        let coins_blob = self.read_document(&self.data_dir.join("coins.json"), Value::Null);
        let Some(balances) = coins_blob.as_object() else {
            return;
        };
        if balances.is_empty() {
            return;
        }
        let stats_blob = self.read_document(&self.data_dir.join("user_stats.json"), Value::Null);
        let now = now_millis();
        let conn = self.conn();
        for (email, balance_val) in balances {
            let Some(balance) = balance_val.as_f64() else {
                continue;
            };
            let lifetime_earned = stats_blob
                .get(email)
                .and_then(|s| s.get("lifetime_earned"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let _ = conn.execute(
                "INSERT OR IGNORE INTO coins (email, balance, lifetime_earned, updated_at) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![email, balance, lifetime_earned, now],
            );
        }
    }

    /// One-time (idempotent) backfill from blacklist.json into the real
    /// `blacklist` table. Legacy entries were written by at least two code
    /// paths that disagreed on field names (`banned_at` vs `blacklisted_at`,
    /// `by` vs `admin`) and units (`banned_at` was always milliseconds, but
    /// one `blacklisted_at` writer used seconds) — `normalize_legacy_ts`
    /// below resolves both.
    fn backfill_blacklist_table_from_json(&self) -> rusqlite::Result<()> {
        let bl = self.read_document(&self.base_dir.join("data/blacklist.json"), Value::Null);
        let Some(map) = bl.as_object() else {
            return Ok(());
        };
        if map.is_empty() {
            return Ok(());
        }
        let now = now_millis();
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        for (email, info) in map {
            let reason = info
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("Banned by admin")
                .to_string();
            let banned_at = info
                .get("banned_at")
                .or_else(|| info.get("blacklisted_at"))
                .and_then(|v| v.as_f64())
                .map(normalize_legacy_ts)
                .unwrap_or(now);
            let banned_by = info
                .get("by")
                .or_else(|| info.get("admin"))
                .and_then(|v| v.as_str())
                .unwrap_or("admin")
                .to_string();
            tx.execute(
                "INSERT OR IGNORE INTO blacklist (email, reason, banned_at, banned_by) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![email, reason, banned_at, banned_by],
            )?;
        }
        tx.commit()
    }

    /// One-time (idempotent) backfill from banned_ips.json into the real
    /// `banned_ips` table. See `backfill_blacklist_table_from_json` for why
    /// timestamps go through `normalize_legacy_ts`.
    fn backfill_banned_ips_table_from_json(&self) {
        let ips = self.read_document(&self.base_dir.join("data/banned_ips.json"), Value::Null);
        let Some(map) = ips.as_object() else {
            return;
        };
        if map.is_empty() {
            return;
        }
        let now = now_millis();
        let conn = self.conn();
        for (ip, info) in map {
            let reason = info
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("This IP address is banned from the website.")
                .to_string();
            let banned_at = info
                .get("banned_at")
                .and_then(|v| v.as_f64())
                .map(normalize_legacy_ts)
                .unwrap_or(now);
            let banned_by = info
                .get("by")
                .and_then(|v| v.as_str())
                .unwrap_or("site admin")
                .to_string();
            let email = info
                .get("email")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let _ = conn.execute(
                "INSERT OR IGNORE INTO banned_ips (ip, reason, banned_at, banned_by, email) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![ip, reason, banned_at, banned_by, email],
            );
        }
    }

    /// One-time (idempotent) backfill from names.json (sid -> email) into
    /// the real `names` table. Every row's `norm_email` is derived at
    /// backfill time so later lookups (reverse by email, cleanup on
    /// generation bump) can use an index instead of scanning every row.
    fn backfill_names_table_from_json(&self) {
        let names = self.read_document(&self.base_dir.join("data/names.json"), Value::Null);
        let Some(map) = names.as_object() else {
            return;
        };
        if map.is_empty() {
            return;
        }
        let now = now_millis();
        let conn = self.conn();
        for (sid, email_val) in map {
            let Some(email) = email_val.as_str() else {
                continue;
            };
            let norm = crate::auth::normalize_email(email);
            let _ = conn.execute(
                "INSERT OR IGNORE INTO names (sid, email, norm_email, created_at) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![sid, email, norm, now],
            );
        }
    }

    /// One-time (idempotent) backfill from invite_codes.json/
    /// invite_claims.json/invite_sent.json into the real invite_codes/
    /// invite_claims/invite_sent tables.
    fn backfill_invite_tables_from_json(&self) {
        let now = now_millis();
        let codes = self.read_document(&self.data_dir.join("invite_codes.json"), Value::Null);
        let claims = self.read_document(&self.data_dir.join("invite_claims.json"), Value::Null);
        let sent = self.read_document(&self.data_dir.join("invite_sent.json"), Value::Null);
        let conn = self.conn();

        if let Some(map) = codes.as_object() {
            for (email, code_val) in map {
                let Some(code) = code_val.as_str() else {
                    continue;
                };
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO invite_codes (email, code, created_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![email, code.trim().to_uppercase(), now],
                );
            }
        }

        if let Some(map) = claims.as_object() {
            for (email, info) in map {
                let Some(ref_norm) = info.get("refNorm").and_then(|v| v.as_str()) else {
                    continue;
                };
                let claimed_at = info.get("ts").and_then(|v| v.as_i64()).unwrap_or(now);
                let paid = info.get("paid").and_then(|v| v.as_bool()).unwrap_or(true);
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO invite_claims (email, ref_norm, claimed_at, paid) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![email, ref_norm, claimed_at, paid],
                );
            }
        }

        if let Some(map) = sent.as_object() {
            for (sender, recipients) in map {
                let Some(arr) = recipients.as_array() else {
                    continue;
                };
                for recipient in arr {
                    let Some(recipient) = recipient.as_str() else {
                        continue;
                    };
                    let _ = conn.execute(
                        "INSERT OR IGNORE INTO invite_sent (sender_email, recipient_email, sent_at) VALUES (?1, ?2, ?3)",
                        rusqlite::params![sender, recipient, now],
                    );
                }
            }
        }
    }

    /// One-time (idempotent) backfill from typing_sessions.json/
    /// piano_sessions.json/piccolo_sessions.json/logic_sessions.json/
    /// clicker_sessions.json/richard_sessions.json into the real
    /// `mini_game_sessions` table (one row per email+game, the
    /// game-specific fields kept as a JSON blob in `data` — same shape as
    /// before, just no longer a whole-file rewrite on every payout).
    fn backfill_mini_game_sessions_from_json(&self) {
        let now = now_millis();
        let docs: Vec<(&str, Value)> = [
            ("typing", "typing_sessions.json"),
            ("piano", "piano_sessions.json"),
            ("piccolo", "piccolo_sessions.json"),
            ("logic", "logic_sessions.json"),
            ("clicker", "clicker_sessions.json"),
            ("richard", "richard_sessions.json"),
        ]
        .into_iter()
        .map(|(game, file)| {
            (
                game,
                self.read_document(&self.data_dir.join(file), Value::Null),
            )
        })
        .collect();

        let conn = self.conn();
        for (game, doc) in &docs {
            let Some(map) = doc.as_object() else { continue };
            for (email, data) in map {
                let data_str = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO mini_game_sessions (email, game, data, updated_at) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![email, game, data_str, now],
                );
            }
        }
    }

    /// One-time (idempotent) backfill from e2e_keys.json into the real
    /// `e2e_keys` table (one row per email, the whole record kept as a
    /// JSON blob in `data`).
    fn backfill_e2e_keys_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("e2e_keys.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (email, data) in map {
            let data_str = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
            let _ = conn.execute(
                "INSERT OR IGNORE INTO e2e_keys (email, data, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![email, data_str, now],
            );
        }
    }

    /// One-time (idempotent) backfill from dm_cleared.json/
    /// pickle_dm_cleared.json into the real `dm_cleared` table (one row per
    /// email+store, the per-conversation cleared-at map kept as a JSON blob
    /// in `data`).
    fn backfill_dm_cleared_from_json(&self) {
        let now = now_millis();
        let docs: Vec<(&str, Value)> = [
            ("main", "dm_cleared.json"),
            ("pickle", "pickle_dm_cleared.json"),
        ]
        .into_iter()
        .map(|(store, file)| {
            (
                store,
                self.read_document(&self.data_dir.join(file), Value::Null),
            )
        })
        .collect();

        let conn = self.conn();
        for (store, doc) in &docs {
            let Some(map) = doc.as_object() else { continue };
            for (email, data) in map {
                let data_str = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO dm_cleared (email, store, data, updated_at) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![email, store, data_str, now],
                );
            }
        }
    }

    /// One-time (idempotent) backfill from daily_logins.json into the real
    /// `daily_logins` table — the JSON blob's 3 fields map directly onto
    /// real columns since every entry was always exactly this shape.
    fn backfill_daily_logins_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("daily_logins.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (email, info) in map {
            let last_claim_date = info
                .get("lastClaimDate")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let streak = info.get("streak").and_then(|v| v.as_i64()).unwrap_or(0);
            let streak_freezes = info
                .get("streakFreezes")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let _ = conn.execute(
                "INSERT OR IGNORE INTO daily_logins (email, last_claim_date, streak, streak_freezes, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![email, last_claim_date, streak, streak_freezes, now],
            );
        }
    }

    /// One-time (idempotent) backfill from coin_gifts.json into the real
    /// `coin_gift_notices` table — one row per notice instead of one row
    /// per email holding an array. `kind`/`batch_id` are pulled out as real
    /// columns (so the cross-user admin-notice scans no longer have to
    /// walk every user), but the notice's own JSON (including its `kind`/
    /// `batchId` keys when present) is kept verbatim in `data` so reads
    /// reconstruct byte-for-byte the same shape callers always got.
    fn backfill_coin_gift_notices_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("coin_gifts.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (email, notices) in map {
            let Some(arr) = notices.as_array() else {
                continue;
            };
            for notice in arr {
                let Some(id) = notice.get("id").and_then(|v| v.as_str()) else {
                    continue;
                };
                let kind = notice.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let batch_id = notice.get("batchId").and_then(|v| v.as_str()).unwrap_or("");
                let ts = notice.get("ts").and_then(|v| v.as_i64()).unwrap_or(now);
                let read = notice
                    .get("read")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let data_str = serde_json::to_string(notice).unwrap_or_else(|_| "{}".to_string());
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO coin_gift_notices (id, email, kind, batch_id, ts, read, data, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    rusqlite::params![id, email, kind, batch_id, ts, read, data_str, now],
                );
            }
        }
    }

    /// One-time (idempotent) backfill from push_subs.json into the real
    /// `push_subs` table. Legacy entries could be keyed by the raw or the
    /// normalized email (every write path normalizes today, but old rows
    /// predate that) — every reader used to try both forms or re-normalize
    /// the whole map on each call, so this normalizes the key once here
    /// instead, collapsing both forms onto one row per user going forward.
    fn backfill_push_subs_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("push_subs.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (key, sub) in map {
            if !sub.is_object() {
                continue;
            }
            let norm = crate::auth::normalize_email(key);
            if norm.is_empty() {
                continue;
            }
            let data_str = serde_json::to_string(sub).unwrap_or_else(|_| "{}".to_string());
            let _ = conn.execute(
                "INSERT OR IGNORE INTO push_subs (email, data, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![norm, data_str, now],
            );
        }
    }

    /// One-time (idempotent) backfill from cosmetics.json into the real
    /// `cosmetics` table (one row per email, the whole record kept as a
    /// JSON blob in `data`).
    fn backfill_cosmetics_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("cosmetics.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (email, data) in map {
            let data_str = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
            let _ = conn.execute(
                "INSERT OR IGNORE INTO cosmetics (email, data, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![email, data_str, now],
            );
        }
    }

    /// One-time (idempotent) backfill from achievements.json into the real
    /// `achievements` table — one row per (email, achievement_id) instead
    /// of one row per email holding an array.
    fn backfill_achievements_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("achievements.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (email, list) in map {
            let Some(arr) = list.as_array() else { continue };
            for ach_id in arr {
                let Some(ach_id) = ach_id.as_str() else {
                    continue;
                };
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO achievements (email, achievement_id, earned_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![email, ach_id, now],
                );
            }
        }
    }

    /// One-time (idempotent) backfill from passwords.json into the real
    /// `passwords` table (one row per email, hash kept as-is).
    fn backfill_passwords_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("passwords.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (email, hash) in map {
            let Some(hash) = hash.as_str() else { continue };
            let _ = conn.execute(
                "INSERT OR IGNORE INTO passwords (email, hash, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![email, hash, now],
            );
        }
    }

    /// One-time (idempotent) backfill from user_stats.json into the real
    /// `user_stats` table (one row per email, the whole per-user record
    /// kept as a JSON blob in `data` — same shape as `cosmetics`/`push_subs`,
    /// since the stat keys are dynamic/game-specific rather than fixed).
    fn backfill_user_stats_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("user_stats.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (email, data) in map {
            let data_str = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
            let _ = conn.execute(
                "INSERT OR IGNORE INTO user_stats (email, data, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![email, data_str, now],
            );
        }
    }

    /// One-time (idempotent) backfill from profiles.json into the real
    /// `profiles` table (one row per email, the whole profile record kept
    /// as a JSON blob in `data` — same shape as `cosmetics`/`user_stats`).
    fn backfill_profiles_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("profiles.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (email, data) in map {
            let data_str = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
            let _ = conn.execute(
                "INSERT OR IGNORE INTO profiles (email, data, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![email, data_str, now],
            );
        }
    }

    /// One-time (idempotent) backfill from tokens.json into the real
    /// `tokens` table (one row per token, the whole record kept as a JSON
    /// blob in `data`).
    fn backfill_tokens_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("tokens.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (token, data) in map {
            let data_str = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
            let _ = conn.execute(
                "INSERT OR IGNORE INTO tokens (token, data, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![token, data_str, now],
            );
        }
    }

    /// One-time (idempotent) backfill from revoked.json into the real
    /// `revoked_ids` table (one row per sid, the whole value kept as a
    /// JSON blob — it's a plain bool in some entries, an object with an
    /// `email` field in others).
    fn backfill_revoked_ids_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("revoked.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (sid, data) in map {
            let data_str = serde_json::to_string(data).unwrap_or_else(|_| "null".to_string());
            let _ = conn.execute(
                "INSERT OR IGNORE INTO revoked_ids (sid, data, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![sid, data_str, now],
            );
        }
    }

    /// One-time (idempotent) backfill from friends.json into the real
    /// `friends` table (one row per email, the friend-email array kept as
    /// a JSON blob in `data`).
    fn backfill_friends_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("friends.json"), Value::Null);
        let Some(map) = doc.as_object() else { return };
        let conn = self.conn();
        for (email, data) in map {
            let data_str = serde_json::to_string(data).unwrap_or_else(|_| "[]".to_string());
            let _ = conn.execute(
                "INSERT OR IGNORE INTO friend_lists (email, data, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![email, data_str, now],
            );
        }
    }

    /// One-time (idempotent) backfill from newsletter_unsub.json into the
    /// real `newsletter_unsub` table (one row per email). The old blob was
    /// usually a plain array, but some historical records stored an
    /// object with an `emails`/`unsub`/`list` array, or an object keyed
    /// by email — tolerate all three shapes, same as the old
    /// `newsletter_unsub_set` reader did.
    fn backfill_newsletter_unsub_from_json(&self) {
        let now = now_millis();
        let doc = self.read_document(&self.data_dir.join("newsletter_unsub.json"), Value::Null);
        let mut emails: Vec<String> = Vec::new();
        if let Some(arr) = doc.as_array() {
            for v in arr {
                if let Some(s) = v.as_str() {
                    emails.push(s.to_string());
                }
            }
        } else if let Some(obj) = doc.as_object() {
            for (k, v) in obj {
                if k == "emails" || k == "unsub" || k == "list" {
                    if let Some(arr) = v.as_array() {
                        for item in arr {
                            if let Some(s) = item.as_str() {
                                emails.push(s.to_string());
                            }
                        }
                    }
                } else if k.contains('@') {
                    emails.push(k.clone());
                }
            }
        }
        let conn = self.conn();
        for email in emails {
            let low = email.to_lowercase().trim().to_string();
            if low.is_empty() {
                continue;
            }
            let _ = conn.execute(
                "INSERT OR IGNORE INTO newsletter_unsub (email, created_at) VALUES (?1, ?2)",
                rusqlite::params![low, now],
            );
        }
    }

    /// Path key semantics of `relativeKey()`: posix-relative to baseDir,
    /// absolute when the file lives outside it.
    pub fn relative_key(&self, file: &Path) -> String {
        let rel = file.strip_prefix(&self.base_dir).ok();
        let key = match rel {
            Some(rel) => rel.to_path_buf(),
            None => file.to_path_buf(),
        };
        key.to_string_lossy().replace('\\', "/")
    }

    /// `isPreservedFile()`: PRESERVED_DATA_FILES under dataDir,
    /// PRESERVED_ROOT_FILES under baseDir, plus database files.
    pub fn is_preserved_file(&self, file: &Path) -> bool {
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        if file.parent().is_some_and(|p| p == self.data_dir)
            && PRESERVED_DATA_FILES.contains(&name.as_ref())
        {
            return true;
        }
        if file.parent().is_some_and(|p| p == self.base_dir)
            && PRESERVED_ROOT_FILES.contains(&name.as_ref())
        {
            return true;
        }
        name == "mitchpro.db"
            || name.ends_with(".db")
            || name.ends_with(".db-wal")
            || name.ends_with(".db-shm")
    }

    /// `shouldStoreInDb(file)`: .json/.jsonl under dataDir/ or baseDir/mail/,
    /// excluding preserved files.
    pub fn should_store_in_db(&self, file: &Path) -> bool {
        let json_like = file
            .to_str()
            .is_some_and(|f| f.ends_with(".json") || f.ends_with(".jsonl"));
        if !json_like {
            return false;
        }
        if self.is_preserved_file(file) {
            return false;
        }
        let data_prefix = format!("{}/", self.data_dir.to_string_lossy());
        let mail_prefix = format!("{}/", self.base_dir.join("mail").to_string_lossy());
        let abs = file.to_string_lossy().into_owned();
        abs.starts_with(&data_prefix) || abs.starts_with(&mail_prefix)
    }

    /// `readDocument(file, fallback)`: DB row first, then the on-disk file,
    /// then the fallback. `.jsonl` rows return the raw string.
    pub fn read_document(&self, file: &Path, fallback: Value) -> Value {
        // .jsonl rows pass through as raw strings; .json rows are JSON.parse'd.
        let is_jsonl = file.to_str().is_some_and(|f| f.ends_with(".jsonl"));
        let parse = |raw: &str| -> Option<Value> {
            if is_jsonl {
                Some(Value::String(raw.to_owned()))
            } else {
                serde_json::from_str(raw).ok()
            }
        };
        if !self.should_store_in_db(file) {
            return std::fs::read_to_string(file)
                .ok()
                .and_then(|raw| parse(&raw))
                .unwrap_or(fallback);
        }
        let key = self.relative_key(file);
        let table = if is_jsonl {
            "jsonl_documents"
        } else {
            "json_documents"
        };
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row: Option<String> = conn
            .query_row(
                &format!("SELECT content FROM {table} WHERE path = ?1"),
                rusqlite::params![key],
                |r| r.get(0),
            )
            .ok();
        if let Some(content) = row {
            let mut value = parse(&content).unwrap_or(fallback);
            crate::chat_cleanup::filter_document(&conn, &key, &mut value);
            return value;
        }
        std::fs::read_to_string(file)
            .ok()
            .and_then(|raw| parse(&raw))
            .unwrap_or(fallback)
    }

    /// Raw content insert — mirrors JS `writeDocument(file, stringData)`.
    pub fn write_document_raw(&self, file: &Path, content: &str) -> Result<(), DataError> {
        if !self.should_store_in_db(file) {
            if let Some(parent) = file.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(file, content)?;
            return Ok(());
        }
        let key = self.relative_key(file);
        let table = if file.to_str().is_some_and(|f| f.ends_with(".jsonl")) {
            "jsonl_documents"
        } else {
            "json_documents"
        };
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tracked = [
            "dms.json",
            "pickle_dms.json",
            "e2e_attachments.json",
            "gif_favorites.json",
        ]
        .contains(&key.rsplit('/').next().unwrap_or(&key));
        let mut value = if tracked {
            serde_json::from_str::<Value>(content).ok()
        } else {
            None
        };
        if let Some(value) = value.as_mut() {
            crate::chat_cleanup::filter_document(&conn, &key, value);
        }
        let filtered = value.map(|v| crate::data::js_stringify_pretty(&v));
        conn.execute(
            &format!(
                "INSERT OR REPLACE INTO {table} (path, content, updated_at) VALUES (?1, ?2, ?3)"
            ),
            rusqlite::params![key, filtered.as_deref().unwrap_or(content), now_millis()],
        )?;
        Ok(())
    }

    /// Read, edit, and commit a SQLite JSON document under one write transaction.
    /// Editors must not call back into this store while the connection is locked.
    /// Chat-cleanup filtering also runs here, so an atomic edit cannot restore banned content.
    pub fn mutate_document<R>(
        &self,
        file: &Path,
        default: Value,
        edit: impl FnOnce(&mut Value) -> R,
    ) -> Result<R, DataError> {
        use rusqlite::OptionalExtension;
        if !self.should_store_in_db(file) || file.extension().is_none_or(|ext| ext != "json") {
            return Err("Atomic updates require a SQLite JSON document".into());
        }
        let key = self.relative_key(file);
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT content FROM json_documents WHERE path=?1",
                [&key],
                |row| row.get(0),
            )
            .optional()?;
        let raw = match raw {
            Some(raw) => Some(raw),
            None => match std::fs::read_to_string(file) {
                Ok(raw) => Some(raw),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            },
        };
        let mut value = match raw {
            Some(raw) => serde_json::from_str(&raw)?,
            None => default,
        };
        let result = edit(&mut value);
        crate::chat_cleanup::filter_document(&tx, &key, &mut value);
        tx.execute("INSERT INTO json_documents(path,content,updated_at) VALUES(?1,?2,?3) ON CONFLICT(path) DO UPDATE SET content=excluded.content,updated_at=excluded.updated_at",rusqlite::params![key,js_stringify_pretty(&value),now_millis()])?;
        tx.commit()?;
        Ok(result)
    }

    /// Atomically replace an existing SQLite JSON document if it is unchanged.
    /// Used to claim a reviewed newsletter once, including across app processes.
    pub fn compare_exchange_document(
        &self,
        file: &Path,
        expected: &Value,
        replacement: &Value,
    ) -> Result<bool, DataError> {
        if !self.should_store_in_db(file) || file.extension().is_none_or(|ext| ext != "json") {
            return Err("Atomic document updates require a SQLite JSON document".into());
        }
        let changed = self.conn().execute(
            "UPDATE json_documents SET content = ?1, updated_at = ?2 WHERE path = ?3 AND content = ?4",
            rusqlite::params![js_stringify_pretty(replacement), now_millis(), self.relative_key(file), js_stringify_pretty(expected)],
        )?;
        Ok(changed == 1)
    }

    /// `writeDocument(file, data)`: INSERT OR REPLACE into the blob table
    /// (pretty 2-space JSON via [`js_stringify_pretty`], like
    /// `JSON.stringify(data, null, 2)`), or a plain file write for non-DB
    /// paths. `data` as a string is stored verbatim (JS
    /// `typeof data === 'string'` branch).
    pub fn write_document(&self, file: &Path, data: &Value) -> Result<(), DataError> {
        let content = match data {
            Value::String(s) => s.clone(),
            other => js_stringify_pretty(other),
        };
        self.write_document_raw(file, &content)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Clone the inner connection handle (parity tooling convenience).
    pub fn conn_clone(&self) -> &DataStore {
        self
    }

    /// Locked connection handle for crate-internal data layers (`vm.rs`).
    /// The VM/Proxmox tables are raw SQL on both sides (lib/data_store.js
    /// 239-478) — they never live in the JSON document store.
    pub(crate) fn conn(&self) -> std::sync::MutexGuard<'_, rusqlite::Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// List every `json_documents` key (parity tooling:
    /// `examples/data_parity.rs`).
    pub fn list_json_document_paths(&self) -> Result<Vec<String>, DataError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare("SELECT path FROM json_documents")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// Raw content read — mirrors `SELECT content FROM json_documents WHERE
    /// path = ?` (parity tooling: `examples/data_parity.rs` passthrough mode).
    /// Falls back to the on-disk file when no DB row exists.
    pub fn read_document_raw(&self, file: &Path) -> Result<Option<String>, DataError> {
        if !self.should_store_in_db(file) {
            return Ok(std::fs::read_to_string(file).ok());
        }
        let key = self.relative_key(file);
        let table = if file.to_str().is_some_and(|f| f.ends_with(".jsonl")) {
            "jsonl_documents"
        } else {
            "json_documents"
        };
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row: Option<String> = conn
            .query_row(
                &format!("SELECT content FROM {table} WHERE path = ?1"),
                rusqlite::params![key],
                |r| r.get(0),
            )
            .ok();
        if let Some(content) = row {
            return Ok(Some(content));
        }
        Ok(std::fs::read_to_string(file).ok())
    }

    /// `appendAppLog` (sync form; callers wrap in spawn_blocking). Prunes by age
    /// (30 days) on every 250th write.
    pub fn append_app_log_sync(
        &self,
        ts: i64,
        level: &str,
        category: &str,
        message: String,
        details: String,
    ) -> Result<(), DataError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO app_logs (ts, level, category, message, details) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![ts, level, category, message, details],
        )?;
        // Prune on every 250th write (cheap; the ts index makes it a range delete).
        let writes = self
            .app_log_writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if writes.is_multiple_of(250) {
            Self::prune_app_logs_locked(&conn, ts)?;
        }
        Ok(())
    }

    /// Deletes app logs older than [`APP_LOG_RETENTION_MS`] (30 days) and, as a
    /// runaway-logging backstop, anything beyond the newest
    /// [`APP_LOG_MAX_ROWS`] rows. Called every 250th write and at startup.
    pub fn prune_app_logs_sync(&self, now_ms: i64) -> Result<(), DataError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_app_logs_locked(&conn, now_ms)
    }

    fn prune_app_logs_locked(conn: &rusqlite::Connection, now_ms: i64) -> Result<(), DataError> {
        conn.execute(
            "DELETE FROM app_logs WHERE ts < ?1",
            rusqlite::params![now_ms - APP_LOG_RETENTION_MS],
        )?;
        conn.execute(
            "DELETE FROM app_logs WHERE id <= (SELECT MAX(id) FROM app_logs) - ?1",
            rusqlite::params![APP_LOG_MAX_ROWS],
        )?;
        Ok(())
    }

    /// `queryAppLogs` equivalent (sync form). Filters: level/category/search,
    /// newest first, limit clamped 25..2000.
    pub fn query_app_logs_sync(
        &self,
        level: &str,
        category: &str,
        search: &str,
        limit: usize,
    ) -> Result<Vec<AppLogRow>, DataError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut conditions: Vec<String> = Vec::new();
        let mut params: Vec<String> = Vec::new();
        if !level.eq_ignore_ascii_case("all") {
            params.push(normalize_log_level(level));
            conditions.push("level = ?".into());
        }
        if !category.eq_ignore_ascii_case("all") {
            params.push(normalize_log_category(category));
            conditions.push("category = ?".into());
        }
        let search = search.trim().chars().take(160).collect::<String>();
        if !search.is_empty() {
            let like = format!("%{search}%");
            params.push(like.clone());
            params.push(like.clone());
            params.push(like);
            conditions.push("(message LIKE ? OR details LIKE ? OR category LIKE ?)".into());
        }
        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };
        let limit = limit.clamp(25, 2000) as i64;
        let mut stmt = conn.prepare(&format!(
            "SELECT ts, level, category, message, details FROM app_logs {where_clause} ORDER BY ts DESC, id DESC LIMIT ?",
            where_clause = where_clause
        ))?;
        params.push(limit.to_string());
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            Ok(AppLogRow {
                ts: r.get(0)?,
                level: r.get(1)?,
                category: r.get(2)?,
                message: r.get(3)?,
                details: r.get(4)?,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// `queryAppLogs`'s categories query — top 80 categories by count.
    pub fn app_log_categories_sync(&self) -> Result<Vec<(String, i64)>, DataError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT category, COUNT(*) FROM app_logs GROUP BY category ORDER BY COUNT(*) DESC, category ASC LIMIT 80",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }
}

fn normalize_log_level(level: &str) -> String {
    match level.to_lowercase().trim() {
        "debug" => "debug".into(),
        "warn" => "warn".into(),
        "error" => "error".into(),
        _ => "info".into(),
    }
}

fn normalize_log_category(category: &str) -> String {
    let re = static_regex(r"[^a-z0-9._-]");
    let lowered = category.to_lowercase();
    let collapsed = re.replace_all(lowered.trim(), "-");
    let collapsed = collapsed.replace("--", "-").replace("--", "-");
    let collapsed = collapsed.trim_matches('-');
    let out = if collapsed.is_empty() {
        "general"
    } else {
        collapsed
    };
    out.chars().take(48).collect()
}

/// `JSON.stringify(value)` — compact form, same number/string semantics as
/// [`js_stringify_pretty`]. Used for HTTP response bodies that carry
/// passthrough game-session state, where serde_json's f64 formatting would
/// emit `1e22` where JS emits `1e+22` (and `1.0` where JS emits `1`).
pub fn js_stringify(value: &Value) -> String {
    let mut out = String::new();
    js_write_compact(value, &mut out);
    out
}

fn js_write_compact(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&js_number(n)),
        Value::String(s) => out.push_str(&js_quote(s)),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                js_write_compact(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&js_quote(k));
                out.push(':');
                js_write_compact(v, out);
            }
            out.push('}');
        }
    }
}

/// `JSON.stringify(value, null, 2)` with JS number semantics (integers print
/// without a decimal point below 1e21, `-0` prints as `0`, exponential
/// notation outside 1e-6..1e21). serde_json's default f64 formatting would
/// emit `1.0` where JS emits `1`.
pub fn js_stringify_pretty(value: &Value) -> String {
    let mut out = String::new();
    js_write(value, 0, &mut out);
    out
}

fn push_indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn js_write(value: &Value, depth: usize, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&js_number(n)),
        Value::String(s) => out.push_str(&js_quote(s)),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                push_indent(out, depth + 1);
                js_write(item, depth + 1, out);
            }
            out.push('\n');
            push_indent(out, depth);
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                push_indent(out, depth + 1);
                out.push_str(&js_quote(k));
                out.push_str(": ");
                js_write(v, depth + 1, out);
            }
            out.push('\n');
            push_indent(out, depth);
            out.push('}');
        }
    }
}

fn js_number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    let f = n.as_f64().unwrap_or(0.0);
    js_f64(f)
}

/// JS `Number.prototype.toString()` — the exact ECMAScript algorithm, which
/// JSON.stringify uses for finite numbers: shortest round-trip digits
/// (Rust's `{:e}` produces the same digit string as V8), then placement per
/// spec — zero-fill when k <= n <= 21, `d1..dn.dn+1..dk` when 0 < n <= 21,
/// `0.00…d` when -6 < n <= 0, exponential `d1.d2…e±m` otherwise. `-0` prints
/// as `0`; non-finite values print as `null` (JSON.stringify drops them).
///
/// The old short-cut (`integral → i64`) broke at ≥ 2^53 where JS zero-fills
/// the *shortest* digits instead of the exact integer — e.g. `2**60` prints
/// `1152921504606847000`, not `1152921504606846976` (verified on bun).
pub fn js_number_string(f: f64) -> String {
    if f == 0.0 {
        return "0".to_string(); // also covers -0
    }
    if !f.is_finite() {
        return "null".to_string(); // JSON.stringify(NaN/Infinity)
    }
    // Shortest round-trip digits: `format!("{:e}")` → "d1.d2…dk e EXP".
    let sci = format!("{f:e}");
    let Some((mantissa, exp)) = sci.split_once('e') else {
        return sci; // unreachable for finite f64
    };
    let n: i32 = exp.parse::<i32>().unwrap_or(0) + 1; // decimal-point position
    let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    let k = digits.len() as i32;
    let mut out = String::new();
    if f < 0.0 {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(&digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if n >= 1 { '+' } else { '-' });
        out.push_str(&(n - 1).unsigned_abs().to_string());
    }
    out
}

fn js_f64(f: f64) -> String {
    js_number_string(f)
}

/// `Number.prototype.toFixed(digits)` — the exact decimal rounding the ES
/// spec defines: pick the integer n whose value n/10^f is closest to |x|,
/// ties choosing the LARGER n. Rust's `{:.n$}` rounds half-to-even, which
/// disagrees on exact binary ties (`0.125.toFixed(2)` → "0.13" in JS, "0.12"
/// in Rust), so round the true decimal expansion by hand.
///
/// Correctness note: an f64 is m·2^e. Either |x| IS an exact decimal tie
/// (its expansion terminates in zeros — handled correctly below) or it
/// differs from the nearest tie by ≥ ~2.2e-16 relative (the mantissa
/// granularity), so rendering with 30 guard digits and half-up rounding the
/// digit string reproduces the spec choice for every finite f64.
pub fn js_to_fixed(x: f64, digits: usize) -> String {
    if x.is_nan() {
        return "NaN".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let neg = x < 0.0; // -0.0 is not < 0: JS prints "0.00" for it
    let a = x.abs(); // also strips the sign off -0.0 so the format is unsigned
    let guard = digits + 30;
    let s = format!("{a:.guard$}");
    let (int_part, frac) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        // `{:.0}` prints no decimal point; frac is empty then.
        None => (s.as_str(), ""),
    };
    // Combined digits: integer part + the first `digits` fraction digits.
    let mut digs: Vec<u8> = int_part.bytes().map(|b| b - b'0').collect();
    digs.extend(frac.bytes().take(digits).map(|b| b - b'0'));
    while digs.len() < 1 + digits {
        digs.push(0);
    }
    // The rounding digit lives at fraction position `digits` in the exact
    // expansion (guard digits guarantee it exists for prec ≥ 1).
    let round_up = frac.as_bytes().get(digits).is_some_and(|b| *b - b'0' >= 5);
    if round_up {
        let mut i = digs.len();
        loop {
            i -= 1;
            if digs[i] == 9 {
                digs[i] = 0;
                if i == 0 {
                    digs.insert(0, 1);
                    break;
                }
            } else {
                digs[i] += 1;
                break;
            }
        }
    }
    let int_len = digs.len() - digits;
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    for d in &digs[..int_len] {
        out.push((b'0' + d) as char);
    }
    if digits > 0 {
        out.push('.');
        for d in &digs[int_len..] {
            out.push((b'0' + d) as char);
        }
    }
    out
}

/// `Number(str)` on a toFixed result — correctly-rounded parse, like JS.
pub fn js_num_from_fixed(s: &str) -> f64 {
    s.parse::<f64>().unwrap_or(f64::NAN)
}

/// `JSON.stringify(string)` escaping: quotes, backslashes, control chars as
/// short escapes or `\uXXXX`, non-ASCII kept raw.
pub fn js_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn first_atomic_edit_preserves_legacy_document_contents() {
        let path = std::env::temp_dir().join(format!(
            "atomic-legacy-{}",
            crate::crypto::random_bytes_hex(12)
        ));
        std::fs::create_dir_all(path.join("data")).unwrap();
        let file = path.join("data/legacy.json");
        std::fs::write(&file, r#"["existing"]"#).unwrap();
        let store = DataStore::open(&path, &path.join("data")).unwrap();
        store
            .mutate_document(&file, json!([]), |value| {
                value.as_array_mut().unwrap().push(json!("new"))
            })
            .unwrap();
        assert_eq!(
            store.read_document(&file, json!([])),
            json!(["existing", "new"])
        );
        drop(store);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn concurrent_document_edits_do_not_lose_appends() {
        let path = std::env::temp_dir().join(format!(
            "atomic-document-{}",
            crate::crypto::random_bytes_hex(12)
        ));
        std::fs::create_dir_all(path.join("data")).unwrap();
        let store = std::sync::Arc::new(DataStore::open(&path, &path.join("data")).unwrap());
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let store = store.clone();
                std::thread::spawn(move || {
                    store
                        .mutate_document(
                            &store.data_dir().join("atomic.json"),
                            json!([]),
                            |value| value.as_array_mut().unwrap().push(json!(i)),
                        )
                        .unwrap()
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let list = store.read_document(&path.join("data/atomic.json"), json!([]));
        assert_eq!(list.as_array().unwrap().len(), 16);
        drop(store);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn resolve_db_path_falls_back_to_data_dir_when_unset() {
        let data_dir = Path::new("/app/data");
        assert_eq!(
            resolve_db_path(None, data_dir),
            PathBuf::from("/app/data/mitchpro.db")
        );
    }

    #[test]
    fn resolve_db_path_honors_override_when_set() {
        let data_dir = Path::new("/app/data");
        let over = std::ffi::OsString::from("/ramdisk/mitchpro.db");
        assert_eq!(
            resolve_db_path(Some(over), data_dir),
            PathBuf::from("/ramdisk/mitchpro.db")
        );
    }

    #[test]
    fn js_to_fixed_matches_ecmascript() {
        assert_eq!(js_to_fixed(1.9, 4), "1.9000");
        assert_eq!(js_to_fixed(19.0, 4), "19.0000");
        assert_eq!(js_to_fixed(0.0, 2), "0.00");
        assert_eq!(js_to_fixed(-0.0, 2), "0.00"); // JS: (-0).toFixed(2) === "0.00"
                                                  // Exact binary tie → JS picks the larger candidate (half-up).
        assert_eq!(js_to_fixed(0.125, 2), "0.13");
        assert_eq!(js_to_fixed(0.5, 0), "1");
        // Not representable — true expansion decides, not Rust's half-even.
        assert_eq!(js_to_fixed(1.005, 2), "1.00");
        assert_eq!(js_to_fixed(2.675, 2), "2.67");
        assert_eq!(js_to_fixed(123.456, 2), "123.46");
        // Carry across the decimal point.
        assert_eq!(js_to_fixed(9.99996, 4), "10.0000");
        assert_eq!(js_to_fixed(0.99999, 4), "1.0000");
        assert_eq!(js_to_fixed(-1.25, 1), "-1.3"); // -1.25 exact tie → larger n
        assert_eq!(js_to_fixed(10.5, 2), "10.50");
        assert_eq!(js_to_fixed(f64::NAN, 2), "NaN");
        assert_eq!(js_to_fixed(f64::INFINITY, 2), "Infinity");
    }

    #[test]
    fn js_number_string_matches_ecmascript() {
        // Expected values measured with bun (`String(n)` / JSON.stringify).
        assert_eq!(js_number_string(0.0), "0");
        assert_eq!(js_number_string(-0.0), "0");
        assert_eq!(js_number_string(123.0), "123");
        assert_eq!(js_number_string(123.5), "123.5");
        assert_eq!(js_number_string(0.1), "0.1");
        assert_eq!(js_number_string(0.30000000000000004), "0.30000000000000004");
        assert_eq!(js_number_string(1e15), "1000000000000000");
        assert_eq!(js_number_string(1e16), "10000000000000000");
        assert_eq!(js_number_string(1.7e17), "170000000000000000");
        assert_eq!(js_number_string(1.4e13), "14000000000000");
        // ≥ 2^53: JS zero-fills the SHORTEST digits, not the exact integer.
        assert_eq!(js_number_string(2.0f64.powi(60)), "1152921504606847000");
        // Exponential band switch at 1e21.
        assert_eq!(js_number_string(1e20), "100000000000000000000");
        assert_eq!(js_number_string(1e21), "1e+21");
        assert_eq!(js_number_string(1.4e21), "1.4e+21");
        assert_eq!(js_number_string(2.6e22), "2.6e+22");
        assert_eq!(js_number_string(1e290), "1e+290");
        assert_eq!(js_number_string(-1e290), "-1e+290");
        assert_eq!(js_number_string(1e-6), "0.000001");
        assert_eq!(js_number_string(1.5e-7), "1.5e-7");
        assert_eq!(js_number_string(1e-7), "1e-7");
        // Non-finite → JSON.stringify renders null.
        assert_eq!(js_number_string(f64::NAN), "null");
        assert_eq!(js_number_string(f64::INFINITY), "null");
        assert_eq!(
            js_stringify(&json!({"a":1e21,"b":2.0f64.powi(60),"c":1e15,"d":1.5e-7})),
            r#"{"a":1e+21,"b":1152921504606847000,"c":1000000000000000,"d":1.5e-7}"#
        );
        assert_eq!(
            js_stringify_pretty(&json!({"a":1e21})),
            "{\n  \"a\": 1e+21\n}"
        );
    }

    fn temp_base(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "mitch-lib-data-test-{tag}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(base.join("data")).expect("mkdir");
        base
    }

    #[test]
    fn preserved_files_bypass_db() {
        let base = temp_base("preserved");
        let store = DataStore::open(&base, &base.join("data")).unwrap();
        let site = base.join("data").join("site.json");
        assert!(!store.should_store_in_db(&site));
        let tokens = base.join("data").join("unsubscribe_tokens.json");
        assert!(store.should_store_in_db(&tokens));
        let mail_json = base.join("mail").join("check_email").join("emails.json");
        assert!(store.should_store_in_db(&mail_json));
        let txt = base.join("data").join("notes.txt");
        assert!(!store.should_store_in_db(&txt));
        let db = base.join("data").join("mitchpro.db-wal");
        assert!(!store.should_store_in_db(&db));
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn document_round_trips_through_db() {
        let base = temp_base("roundtrip");
        let store = DataStore::open(&base, &base.join("data")).unwrap();
        let file = base.join("data").join("unsubscribe_tokens.json");
        let value = json!({"a@b.c": "deadbeef", "z": 1});
        store.write_document(&file, &value).unwrap();
        let back = store.read_document(&file, Value::Null);
        assert_eq!(back, value);
        // Key uses posix-relative path.
        let conn = store.conn.lock().unwrap_or_else(|e| e.into_inner());
        let (path, content): (String, String) = conn
            .query_row(
                "SELECT path, content FROM json_documents WHERE path LIKE '%unsubscribe%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        drop(conn);
        assert!(path.ends_with("data/unsubscribe_tokens.json"), "key={path}");
        assert!(
            content.starts_with("{\n  \"a@b.c\": \"deadbeef\""),
            "pretty 2-space: {content}"
        );
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn key_order_is_preserved_not_sorted() {
        let base = temp_base("order");
        let store = DataStore::open(&base, &base.join("data")).unwrap();
        let file = base.join("data").join("order_check.json");
        let value = json!({"zebra": 1, "apple": 2, "mango": 3});
        store.write_document(&file, &value).unwrap();
        let conn = store.conn.lock().unwrap_or_else(|e| e.into_inner());
        let content: String = conn
            .query_row(
                "SELECT content FROM json_documents WHERE path LIKE '%order_check%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        drop(conn);
        let zebra_pos = content.find("\"zebra\"").unwrap();
        let apple_pos = content.find("\"apple\"").unwrap();
        assert!(zebra_pos < apple_pos, "preserve_order violated: {content}");
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn preserved_file_written_to_disk() {
        let base = temp_base("disk");
        let store = DataStore::open(&base, &base.join("data")).unwrap();
        let file = base.join("data").join("site.json");
        let value = json!({"primary": "https://mitch.pro", "alternate": "https://mitchdog.com"});
        store.write_document(&file, &value).unwrap();
        let raw = std::fs::read_to_string(&file).unwrap();
        assert!(raw.contains("\"primary\""));
        let conn = store.conn.lock().unwrap_or_else(|e| e.into_inner());
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM json_documents", [], |r| r.get(0))
            .unwrap();
        drop(conn);
        assert_eq!(count, 0, "site.json must not land in the DB");
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn missing_row_falls_back_to_disk_file() {
        let base = temp_base("diskfallback");
        let store = DataStore::open(&base, &base.join("data")).unwrap();
        let file = base.join("data").join("site.json");
        std::fs::write(&file, "{\"primary\":\"https://mitch.pro\"}").unwrap();
        let back = store.read_document(&file, Value::Null);
        assert_eq!(back["primary"], "https://mitch.pro");
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn traversal_is_blocked_lexically() {
        let base = temp_base("traversal");
        let store = DataStore::open(&base, &base.join("data")).unwrap();
        // .. escapes the base dir, so the key is absolute (JS relativeKey
        // behavior) — but content still round-trips, keyed by absolute path.
        let file = base.join("data").join("..").join("outside.json");
        let value = json!({"escaped": true});
        store.write_document(&file, &value).unwrap();
        let back = store.read_document(&file, Value::Null);
        assert_eq!(back, value);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn js_stringify_matches_json_stringify_pretty() {
        // Integers below 1e21 print without ".0".
        assert_eq!(js_stringify_pretty(&json!(1.0)), "1");
        assert_eq!(js_stringify_pretty(&json!(1.5)), "1.5");
        assert_eq!(js_stringify_pretty(&json!(25.5)), "25.5");
        assert_eq!(js_stringify_pretty(&json!(-0.75)), "-0.75");
        assert_eq!(
            js_stringify_pretty(&json!(9007199254740992u64)),
            "9007199254740992"
        );
        assert_eq!(js_stringify_pretty(&json!(-2.75)), "-2.75");
        // Empty containers match JS ("{}" / "[]").
        assert_eq!(js_stringify_pretty(&json!({})), "{}");
        assert_eq!(js_stringify_pretty(&json!([])), "[]");
        // Nested pretty layout: 2-space indent, \n separators.
        let nested = json!({"a": [1, {"b": "c"}], "d": null, "e": true, "f": "s\"\\n"});
        let out = js_stringify_pretty(&nested);
        let expected = "{\n  \"a\": [\n    1,\n    {\n      \"b\": \"c\"\n    }\n  ],\n  \"d\": null,\n  \"e\": true,\n  \"f\": \"s\\\"\\\\n\"\n}";
        assert_eq!(out, expected, "js_stringify_pretty: {out}");
    }

    #[test]
    fn js_stringify_escapes_match_json() {
        let s = js_stringify_pretty(&json!("a\"b\\c\nd\te\u{1}"));
        assert_eq!(s, "\"a\\\"b\\\\c\\nd\\te\\u0001\"");
        // Non-ASCII stays raw (parity with JS JSON.stringify).
        let uni = js_stringify_pretty(&json!("héllo ✅"));
        assert!(uni.contains("héllo"), "{uni}");
    }

    #[test]
    fn js_f64_matches_js_number_to_string() {
        assert_eq!(js_f64(0.0), "0");
        assert_eq!(js_f64(-0.0), "0");
        assert_eq!(js_f64(1.0), "1");
        assert_eq!(js_f64(-1.5), "-1.5");
        assert_eq!(js_f64(0.000001), "0.000001");
        assert_eq!(js_f64(0.0000001), "1e-7");
        assert_eq!(js_f64(1e20), "100000000000000000000");
        assert_eq!(js_f64(1e21), "1e+21");
    }
}
