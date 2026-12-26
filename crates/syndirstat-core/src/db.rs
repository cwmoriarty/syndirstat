use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::models::{
    AccessError, AppSettings, BloatReport, BtrfsInfo, ComparisonResult, DedupeMode, ExtensionStat,
    ScanSchedule, ScanSnapshot, ShareSize, SnapshotSummary, VideoStoryboard, VolumeInfo,
    new_uuid_v4, now_rfc3339, now_unix_secs, unix_to_rfc3339,
};
pub use crate::models::{ArchiveEntryRow, CachedHashRow, JournalEntry, MediaSignatureRow};
use crate::platform::ensure_local_db_dir;
use crate::tree_json::{read_tree_gzip, write_tree_gzip};

const DEFAULT_LIST_LIMIT: usize = 100;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS snapshots (
    id TEXT PRIMARY KEY,
    created_at DATETIME NOT NULL,
    volume_path TEXT NOT NULL,
    root_path TEXT NOT NULL,
    total_bytes INTEGER NOT NULL,
    total_allocated INTEGER NOT NULL,
    total_files INTEGER NOT NULL,
    total_dirs INTEGER NOT NULL,
    duration_secs REAL NOT NULL,
    extensions_json TEXT,
    volume_info_json TEXT,
    meta_json TEXT,
    bloat_json TEXT,
    tree_gzip BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_snapshots_created ON snapshots(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_snapshots_root ON snapshots(root_path);

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS schedules (
    id TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    frequency TEXT NOT NULL,
    hour INTEGER NOT NULL DEFAULT 3,
    minute INTEGER NOT NULL DEFAULT 0,
    weekday INTEGER NOT NULL DEFAULT 0,
    enabled INTEGER NOT NULL DEFAULT 1,
    last_run_at TEXT DEFAULT '',
    next_run_at TEXT DEFAULT '',
    last_status TEXT DEFAULT '',
    last_error TEXT DEFAULT '',
    created_at TEXT NOT NULL,
    auto_dedupe_mode TEXT DEFAULT '',
    dedupe_alert_gb REAL NOT NULL DEFAULT 0,
    last_dedupe_groups INTEGER,
    last_dedupe_reclaimable_bytes INTEGER,
    last_dedupe_at TEXT DEFAULT '',
    last_dedupe_note TEXT DEFAULT ''
);

CREATE TABLE IF NOT EXISTS file_hashes (
    path TEXT NOT NULL,
    algo TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_sec INTEGER NOT NULL,
    mtime_nsec INTEGER NOT NULL,
    digest TEXT NOT NULL,
    PRIMARY KEY (path, algo)
);

CREATE TABLE IF NOT EXISTS archive_entries (
    archive_path TEXT NOT NULL,
    archive_size INTEGER NOT NULL,
    archive_mtime_sec INTEGER NOT NULL,
    archive_mtime_nsec INTEGER NOT NULL,
    entry_path TEXT NOT NULL,
    uncompressed_size INTEGER NOT NULL,
    crc32 INTEGER NOT NULL,
    block_offset INTEGER NOT NULL,
    depth INTEGER NOT NULL,
    indexed_depth INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (archive_path, entry_path)
);
DROP INDEX IF EXISTS idx_archive_entries_path;

CREATE TABLE IF NOT EXISTS media_signatures (
    path TEXT NOT NULL,
    mtime_ns INTEGER NOT NULL,
    size INTEGER NOT NULL,
    kind TEXT NOT NULL,
    hash_type TEXT NOT NULL,
    hash_bits INTEGER NOT NULL,
    signature_blob BLOB NOT NULL,
    width INTEGER,
    height INTEGER,
    duration_ms INTEGER,
    codec TEXT,
    bitrate INTEGER,
    exif_fields INTEGER NOT NULL DEFAULT 0,
    exif_timestamp INTEGER,
    corrupt INTEGER NOT NULL DEFAULT 0,
    corrupt_reason TEXT,
    PRIMARY KEY (path, kind, hash_type, hash_bits)
);
DROP INDEX IF EXISTS idx_media_signatures_path;
CREATE INDEX IF NOT EXISTS idx_media_signatures_kind_hash ON media_signatures(kind, hash_type, hash_bits);

CREATE TABLE IF NOT EXISTS video_storyboards (
    path TEXT PRIMARY KEY,
    mtime_ns TEXT NOT NULL,
    size INTEGER NOT NULL,
    frames INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    jpeg_blob BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS remediation_journal (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at TEXT NOT NULL,
    action TEXT NOT NULL,
    dry_run INTEGER NOT NULL,
    group_id TEXT NOT NULL,
    keeper_path TEXT NOT NULL,
    target_path TEXT NOT NULL,
    dest_path TEXT,
    logical_bytes INTEGER NOT NULL,
    physical_freed_bytes INTEGER NOT NULL,
    status TEXT NOT NULL,
    error TEXT
);
CREATE INDEX IF NOT EXISTS idx_journal_created ON remediation_journal(id DESC);
"#;

#[derive(Debug)]
pub enum DbError {
    NetworkFilesystem(String),
    NotFound(String),
    InvalidInput(String),
    Sqlite(rusqlite::Error),
    Io(io::Error),
    Json(serde_json::Error),
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NetworkFilesystem(msg) => write!(f, "{msg}"),
            Self::NotFound(msg) => write!(f, "{msg}"),
            Self::InvalidInput(msg) => write!(f, "{msg}"),
            Self::Sqlite(err) => write!(f, "sqlite error: {err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Json(err) => write!(f, "JSON error: {err}"),
        }
    }
}

impl std::error::Error for DbError {}

impl From<rusqlite::Error> for DbError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

impl From<io::Error> for DbError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for DbError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SnapshotMeta {
    recycle_bytes: u64,
    syno_meta_bytes: u64,
    hardlink_saved_bytes: u64,
    inaccessible_dirs: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    access_errors: Vec<AccessError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    btrfs_info: Option<BtrfsInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    top_children: Vec<ShareSize>,
}

fn u64_to_i64(v: u64) -> i64 {
    v.min(i64::MAX as u64) as i64
}

fn i64_to_u64(v: i64) -> u64 {
    v.max(0) as u64
}

fn normalize_limit(limit: usize) -> i64 {
    let effective = if limit == 0 {
        DEFAULT_LIST_LIMIT
    } else {
        limit
    };
    effective.min(i64::MAX as usize) as i64
}

fn map_summary_row(row: &Row<'_>) -> rusqlite::Result<SnapshotSummary> {
    let meta_json: String = row.get(9)?;
    let top_children = if meta_json.is_empty() {
        Vec::new()
    } else {
        serde_json::from_str::<SnapshotMeta>(&meta_json)
            .map(|m| m.top_children)
            .unwrap_or_default()
    };
    Ok(SnapshotSummary {
        id: row.get(0)?,
        created_at: row.get(1)?,
        volume_path: row.get(2)?,
        root_path: row.get(3)?,
        total_bytes: i64_to_u64(row.get(4)?),
        total_allocated: i64_to_u64(row.get(5)?),
        total_files: i64_to_u64(row.get(6)?),
        total_dirs: i64_to_u64(row.get(7)?),
        duration_secs: row.get(8)?,
        top_children,
    })
}

fn dedupe_mode_to_str(mode: Option<DedupeMode>) -> &'static str {
    match mode {
        Some(DedupeMode::Exact) => "exact",
        Some(DedupeMode::Image) => "image",
        Some(DedupeMode::Video) => "video",
        Some(DedupeMode::Archive) => "archive",
        None => "",
    }
}

fn str_to_dedupe_mode(raw: &str) -> Option<DedupeMode> {
    match raw.trim() {
        "exact" => Some(DedupeMode::Exact),
        "image" => Some(DedupeMode::Image),
        "video" => Some(DedupeMode::Video),
        "archive" => Some(DedupeMode::Archive),
        _ => None,
    }
}

fn existing_table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>, DbError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    Ok(rows.collect::<rusqlite::Result<HashSet<String>>>()?)
}

fn map_schedule_row(row: &Row<'_>) -> rusqlite::Result<ScanSchedule> {
    let enabled_int: i64 = row.get(6)?;
    let last_run: String = row.get(7)?;
    let next_run: String = row.get(8)?;
    let auto_mode_raw: String = row.get(12)?;
    let alert_gb_raw: f64 = row.get(13)?;
    let last_dedupe_groups_raw: Option<i64> = row.get(14)?;
    let last_dedupe_reclaimable_raw: Option<i64> = row.get(15)?;
    let last_dedupe_at_raw: String = row.get(16)?;
    let last_dedupe_note: String = row.get(17)?;
    Ok(ScanSchedule {
        id: row.get(0)?,
        path: row.get(1)?,
        frequency: row.get(2)?,
        hour: row.get(3)?,
        minute: row.get(4)?,
        weekday: row.get(5)?,
        enabled: enabled_int != 0,
        last_run_at: if last_run.is_empty() {
            None
        } else {
            Some(last_run)
        },
        next_run_at: if next_run.is_empty() {
            None
        } else {
            Some(next_run)
        },
        last_status: row.get(9)?,
        last_error: row.get(10)?,
        created_at: row.get(11)?,
        auto_dedupe_mode: str_to_dedupe_mode(&auto_mode_raw),
        dedupe_alert_gb: if alert_gb_raw.is_finite() && alert_gb_raw >= 0.0 {
            alert_gb_raw
        } else {
            0.0
        },
        last_dedupe_groups: last_dedupe_groups_raw.map(i64_to_u64),
        last_dedupe_reclaimable_bytes: last_dedupe_reclaimable_raw.map(i64_to_u64),
        last_dedupe_at: if last_dedupe_at_raw.is_empty() {
            None
        } else {
            Some(last_dedupe_at_raw)
        },
        last_dedupe_note,
    })
}

pub struct Database {
    db_path: PathBuf,
    conn: Mutex<Connection>,
}

impl Database {
    pub fn new(data_dir: &Path) -> Result<Self, DbError> {
        Self::open_internal(data_dir, true)
    }

    pub fn new_unchecked_for_test(data_dir: &Path) -> Result<Self, DbError> {
        Self::open_internal(data_dir, false)
    }

    fn open_internal(data_dir: &Path, check_local_fs: bool) -> Result<Self, DbError> {
        if check_local_fs {
            ensure_local_db_dir(data_dir).map_err(DbError::NetworkFilesystem)?;
        }
        std::fs::create_dir_all(data_dir)?;
        let db_path = data_dir.join("syndirstat.db");
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        Self::migrate(&conn)?;
        Ok(Self {
            db_path,
            conn: Mutex::new(conn),
        })
    }

    fn migrate(conn: &Connection) -> Result<(), DbError> {
        conn.execute_batch(SCHEMA_SQL)?;

        let snapshot_cols = existing_table_columns(conn, "snapshots")?;
        for (col, ty) in [
            ("volume_info_json", "TEXT"),
            ("meta_json", "TEXT"),
            ("bloat_json", "TEXT"),
        ] {
            if !snapshot_cols.contains(col) {
                conn.execute(&format!("ALTER TABLE snapshots ADD COLUMN {col} {ty}"), [])?;
            }
        }

        let schedule_cols = existing_table_columns(conn, "schedules")?;
        for (col, ty) in [
            ("auto_dedupe_mode", "TEXT DEFAULT ''"),
            ("dedupe_alert_gb", "REAL NOT NULL DEFAULT 0"),
            ("last_dedupe_groups", "INTEGER"),
            ("last_dedupe_reclaimable_bytes", "INTEGER"),
            ("last_dedupe_at", "TEXT DEFAULT ''"),
            ("last_dedupe_note", "TEXT DEFAULT ''"),
        ] {
            if !schedule_cols.contains(col) {
                conn.execute(&format!("ALTER TABLE schedules ADD COLUMN {col} {ty}"), [])?;
            }
        }

        let archive_cols = existing_table_columns(conn, "archive_entries")?;
        if !archive_cols.contains("indexed_depth") {
            conn.execute(
                "ALTER TABLE archive_entries ADD COLUMN indexed_depth INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        Ok(())
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn save_snapshot(&self, snap: &ScanSnapshot) -> Result<String, DbError> {
        let id = if snap.id.is_empty() {
            new_uuid_v4()
        } else {
            snap.id.clone()
        };
        let created_at = if snap.created_at.is_empty() {
            now_rfc3339()
        } else {
            snap.created_at.clone()
        };

        // Compress tree JSON and serialize metadata outside the SQLite mutex.
        let mut tree_gzip = Vec::new();
        write_tree_gzip(&mut tree_gzip, &snap.tree)?;

        let exts_json = serde_json::to_string(&snap.extensions)?;
        let vol_json = match &snap.volume_info {
            Some(vol) => serde_json::to_string(vol)?,
            None => String::new(),
        };
        let meta_json = serde_json::to_string(&SnapshotMeta {
            recycle_bytes: snap.recycle_bytes,
            syno_meta_bytes: snap.syno_meta_bytes,
            hardlink_saved_bytes: snap.hardlink_saved_bytes,
            inaccessible_dirs: snap.inaccessible_dirs,
            access_errors: snap.access_errors.clone(),
            btrfs_info: snap.btrfs_info.clone(),
            top_children: snap.tree.top_children(10),
        })?;
        let bloat_json = serde_json::to_string(&snap.bloat_report)?;

        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute(
            "INSERT INTO snapshots (
                id, created_at, volume_path, root_path, total_bytes, total_allocated,
                total_files, total_dirs, duration_secs, extensions_json,
                volume_info_json, meta_json, bloat_json, tree_gzip
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                id,
                created_at,
                snap.volume_path,
                snap.root_path,
                u64_to_i64(snap.total_bytes),
                u64_to_i64(snap.total_allocated),
                u64_to_i64(snap.total_files),
                u64_to_i64(snap.total_dirs),
                snap.duration_secs,
                exts_json,
                vol_json,
                meta_json,
                bloat_json,
                tree_gzip,
            ],
        )?;
        Ok(id)
    }

    pub fn get_snapshot(&self, id: &str) -> Result<ScanSnapshot, DbError> {
        #[allow(clippy::type_complexity)]
        let row_opt: Option<(
            String,
            String,
            String,
            String,
            i64,
            i64,
            i64,
            i64,
            f64,
            String,
            String,
            String,
            String,
            Vec<u8>,
        )> = {
            let conn = self.conn.lock().expect("database mutex poisoned");
            conn.query_row(
                "SELECT id, created_at, volume_path, root_path, total_bytes, total_allocated,
                        total_files, total_dirs, duration_secs, COALESCE(extensions_json, ''),
                        COALESCE(volume_info_json, ''), COALESCE(meta_json, ''),
                        COALESCE(bloat_json, ''), tree_gzip
                 FROM snapshots
                 WHERE id = ?1",
                [id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                        row.get(11)?,
                        row.get(12)?,
                        row.get(13)?,
                    ))
                },
            )
            .optional()?
        };

        let (
            snap_id,
            created_at,
            volume_path,
            root_path,
            total_bytes,
            total_allocated,
            total_files,
            total_dirs,
            duration_secs,
            exts_json,
            vol_json,
            meta_json,
            bloat_json,
            tree_gzip,
        ) = row_opt.ok_or_else(|| DbError::NotFound(format!("snapshot not found: {id}")))?;

        let extensions: Vec<ExtensionStat> = if exts_json.is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(&exts_json).unwrap_or_default()
        };
        let volume_info: Option<VolumeInfo> = if vol_json.is_empty() {
            None
        } else {
            serde_json::from_str(&vol_json).ok()
        };
        let meta: SnapshotMeta = if meta_json.is_empty() {
            SnapshotMeta::default()
        } else {
            serde_json::from_str(&meta_json).unwrap_or_default()
        };
        let bloat_report: BloatReport = if bloat_json.is_empty() {
            BloatReport::default()
        } else {
            serde_json::from_str(&bloat_json).unwrap_or_default()
        };

        let tree = read_tree_gzip(tree_gzip.as_slice())?;

        Ok(ScanSnapshot {
            id: snap_id,
            created_at,
            volume_path,
            root_path,
            total_bytes: i64_to_u64(total_bytes),
            total_allocated: i64_to_u64(total_allocated),
            total_files: i64_to_u64(total_files),
            total_dirs: i64_to_u64(total_dirs),
            duration_secs,
            recycle_bytes: meta.recycle_bytes,
            syno_meta_bytes: meta.syno_meta_bytes,
            hardlink_saved_bytes: meta.hardlink_saved_bytes,
            inaccessible_dirs: meta.inaccessible_dirs,
            access_errors: meta.access_errors,
            extensions,
            volume_info,
            btrfs_info: meta.btrfs_info,
            bloat_report,
            tree: Arc::new(tree),
        })
    }

    pub fn list_snapshots(&self, limit: usize) -> Result<Vec<SnapshotSummary>, DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, created_at, volume_path, root_path, total_bytes, total_allocated,
                    total_files, total_dirs, duration_secs, COALESCE(meta_json, '')
             FROM snapshots
             ORDER BY created_at DESC, rowid DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([normalize_limit(limit)], map_summary_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn latest_snapshot_for_root(
        &self,
        root_path: &str,
    ) -> Result<Option<SnapshotSummary>, DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let summary = conn
            .query_row(
                "SELECT id, created_at, volume_path, root_path, total_bytes, total_allocated,
                        total_files, total_dirs, duration_secs, COALESCE(meta_json, '')
                 FROM snapshots
                 WHERE root_path = ?1
                 ORDER BY created_at DESC, rowid DESC
                 LIMIT 1",
                [root_path],
                map_summary_row,
            )
            .optional()?;
        Ok(summary)
    }

    pub fn delete_snapshot(&self, id: &str) -> Result<(), DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute("DELETE FROM snapshots WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn prune_retention(&self, max_days: i32, max_count: i32) -> Result<u64, DbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        let mut deleted: u64 = 0;

        if max_days > 0 {
            let cutoff_secs = now_unix_secs().saturating_sub(i64::from(max_days) * 86_400);
            let cutoff = unix_to_rfc3339(cutoff_secs);
            deleted += tx.execute("DELETE FROM snapshots WHERE created_at < ?1", [cutoff])? as u64;
        }

        if max_count > 0 {
            deleted += tx.execute(
                "DELETE FROM snapshots WHERE id NOT IN (
                    SELECT id FROM snapshots ORDER BY created_at DESC, rowid DESC LIMIT ?1
                 )",
                [i64::from(max_count)],
            )? as u64;
        }

        tx.commit()?;
        Ok(deleted)
    }

    pub fn compare_snapshots(
        &self,
        base_id: &str,
        target_id: &str,
    ) -> Result<ComparisonResult, DbError> {
        let base = self.get_snapshot(base_id)?;
        let target = self.get_snapshot(target_id)?;
        Ok(crate::diff::diff_snapshots(&base, &target))
    }

    pub fn list_schedules(&self) -> Result<Vec<ScanSchedule>, DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, path, frequency, hour, minute, weekday, enabled,
                    COALESCE(last_run_at, ''), COALESCE(next_run_at, ''),
                    COALESCE(last_status, ''), COALESCE(last_error, ''), created_at,
                    COALESCE(auto_dedupe_mode, ''), COALESCE(dedupe_alert_gb, 0.0),
                    last_dedupe_groups, last_dedupe_reclaimable_bytes,
                    COALESCE(last_dedupe_at, ''), COALESCE(last_dedupe_note, '')
             FROM schedules
             ORDER BY created_at ASC, rowid ASC",
        )?;
        let rows = stmt.query_map([], map_schedule_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_schedule(&self, id: &str) -> Result<ScanSchedule, DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let sched = conn
            .query_row(
                "SELECT id, path, frequency, hour, minute, weekday, enabled,
                        COALESCE(last_run_at, ''), COALESCE(next_run_at, ''),
                        COALESCE(last_status, ''), COALESCE(last_error, ''), created_at,
                        COALESCE(auto_dedupe_mode, ''), COALESCE(dedupe_alert_gb, 0.0),
                        last_dedupe_groups, last_dedupe_reclaimable_bytes,
                        COALESCE(last_dedupe_at, ''), COALESCE(last_dedupe_note, '')
                 FROM schedules
                 WHERE id = ?1",
                [id],
                map_schedule_row,
            )
            .optional()?;
        sched.ok_or_else(|| DbError::NotFound(format!("schedule not found: {id}")))
    }

    pub fn save_schedule(&self, schedule: &mut ScanSchedule) -> Result<(), DbError> {
        if schedule.id.is_empty() {
            schedule.id = new_uuid_v4();
        }
        if schedule.created_at.is_empty() {
            schedule.created_at = now_rfc3339();
        }
        let enabled_int: i64 = if schedule.enabled { 1 } else { 0 };
        let last_run = schedule.last_run_at.as_deref().unwrap_or("");
        let next_run = schedule.next_run_at.as_deref().unwrap_or("");
        let auto_mode = dedupe_mode_to_str(schedule.auto_dedupe_mode);
        let alert_gb = if schedule.dedupe_alert_gb.is_finite() && schedule.dedupe_alert_gb >= 0.0 {
            schedule.dedupe_alert_gb
        } else {
            0.0
        };
        let last_dedupe_groups = schedule.last_dedupe_groups.map(u64_to_i64);
        let last_dedupe_reclaimable = schedule.last_dedupe_reclaimable_bytes.map(u64_to_i64);
        let last_dedupe_at = schedule.last_dedupe_at.as_deref().unwrap_or("");

        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute(
            "INSERT INTO schedules (
                id, path, frequency, hour, minute, weekday, enabled,
                last_run_at, next_run_at, last_status, last_error, created_at,
                auto_dedupe_mode, dedupe_alert_gb, last_dedupe_groups,
                last_dedupe_reclaimable_bytes, last_dedupe_at, last_dedupe_note
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
            ON CONFLICT(id) DO UPDATE SET
                path = excluded.path,
                frequency = excluded.frequency,
                hour = excluded.hour,
                minute = excluded.minute,
                weekday = excluded.weekday,
                enabled = excluded.enabled,
                last_run_at = excluded.last_run_at,
                next_run_at = excluded.next_run_at,
                last_status = excluded.last_status,
                last_error = excluded.last_error,
                auto_dedupe_mode = excluded.auto_dedupe_mode,
                dedupe_alert_gb = excluded.dedupe_alert_gb,
                last_dedupe_groups = excluded.last_dedupe_groups,
                last_dedupe_reclaimable_bytes = excluded.last_dedupe_reclaimable_bytes,
                last_dedupe_at = excluded.last_dedupe_at,
                last_dedupe_note = excluded.last_dedupe_note",
            params![
                schedule.id,
                schedule.path,
                schedule.frequency,
                schedule.hour,
                schedule.minute,
                schedule.weekday,
                enabled_int,
                last_run,
                next_run,
                schedule.last_status,
                schedule.last_error,
                schedule.created_at,
                auto_mode,
                alert_gb,
                last_dedupe_groups,
                last_dedupe_reclaimable,
                last_dedupe_at,
                schedule.last_dedupe_note,
            ],
        )?;
        Ok(())
    }

    pub fn delete_schedule(&self, id: &str) -> Result<(), DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute("DELETE FROM schedules WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn get_settings(&self) -> Result<AppSettings, DbError> {
        let raw = self.get_kv("app_settings")?;
        let Some(raw) = raw else {
            return Ok(AppSettings::default());
        };
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<(), DbError> {
        let raw = serde_json::to_string(settings)?;
        self.set_kv("app_settings", &raw)
    }

    pub fn get_kv(&self, key: &str) -> Result<Option<String>, DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let val = conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(val)
    }

    pub fn set_kv(&self, key: &str, value: &str) -> Result<(), DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn delete_kv(&self, key: &str) -> Result<(), DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
        Ok(())
    }

    pub fn get_cached_hash(
        &self,
        path: &str,
        size: u64,
        mtime_sec: i64,
        mtime_nsec: u32,
        algo: &str,
    ) -> Result<Option<String>, DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT digest FROM file_hashes
             WHERE path = ?1 AND algo = ?2 AND size = ?3 AND mtime_sec = ?4 AND mtime_nsec = ?5",
        )?;
        let digest = stmt
            .query_row(
                params![
                    path,
                    algo,
                    u64_to_i64(size),
                    mtime_sec,
                    i64::from(mtime_nsec)
                ],
                |row| row.get(0),
            )
            .optional()?;
        Ok(digest)
    }

    pub fn get_cached_hashes_batch(
        &self,
        keys: &[(&str, u64, i64, u32)],
        algo: &str,
    ) -> Result<std::collections::HashMap<String, String>, DbError> {
        let mut out = std::collections::HashMap::new();
        if keys.is_empty() {
            return Ok(out);
        }
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT digest FROM file_hashes
             WHERE path = ?1 AND algo = ?2 AND size = ?3 AND mtime_sec = ?4 AND mtime_nsec = ?5",
        )?;
        for &(path, size, mtime_sec, mtime_nsec) in keys {
            if let Some(digest) = stmt
                .query_row(
                    params![
                        path,
                        algo,
                        u64_to_i64(size),
                        mtime_sec,
                        i64::from(mtime_nsec)
                    ],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            {
                out.insert(path.to_string(), digest);
            }
        }
        Ok(out)
    }

    pub fn put_cached_hashes(&self, rows: &[CachedHashRow]) -> Result<(), DbError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO file_hashes (path, algo, size, mtime_sec, mtime_nsec, digest)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(path, algo) DO UPDATE SET
                     size = excluded.size,
                     mtime_sec = excluded.mtime_sec,
                     mtime_nsec = excluded.mtime_nsec,
                     digest = excluded.digest",
            )?;
            for row in rows {
                stmt.execute(params![
                    row.path,
                    row.algo,
                    u64_to_i64(row.size),
                    row.mtime_sec,
                    i64::from(row.mtime_nsec),
                    row.digest,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_cached_archive_entries(
        &self,
        archive_path: &str,
        size: u64,
        mtime_sec: i64,
        mtime_nsec: u32,
    ) -> Result<Option<Vec<ArchiveEntryRow>>, DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT archive_path, archive_size, archive_mtime_sec, archive_mtime_nsec,
                    entry_path, uncompressed_size, crc32, block_offset, depth, indexed_depth
             FROM archive_entries
             WHERE archive_path = ?1
               AND archive_size = ?2
               AND archive_mtime_sec = ?3
               AND archive_mtime_nsec = ?4
             ORDER BY rowid ASC",
        )?;
        let rows = stmt
            .query_map(
                params![
                    archive_path,
                    u64_to_i64(size),
                    mtime_sec,
                    i64::from(mtime_nsec),
                ],
                |row| {
                    let crc_raw: i64 = row.get(6)?;
                    let depth_raw: i64 = row.get(8)?;
                    let indexed_depth_raw: i64 = row.get(9)?;
                    Ok(ArchiveEntryRow {
                        archive_path: row.get(0)?,
                        archive_size: i64_to_u64(row.get(1)?),
                        archive_mtime_sec: row.get(2)?,
                        archive_mtime_nsec: i64_to_u64(row.get(3)?).min(u32::MAX as u64) as u32,
                        entry_path: row.get(4)?,
                        uncompressed_size: i64_to_u64(row.get(5)?),
                        crc32: crc_raw.clamp(0, i64::from(u32::MAX)) as u32,
                        block_offset: i64_to_u64(row.get(7)?),
                        depth: depth_raw.clamp(0, i64::from(u8::MAX)) as u8,
                        indexed_depth: indexed_depth_raw.clamp(0, i64::from(u8::MAX)) as u8,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        if rows.is_empty() {
            Ok(None)
        } else {
            Ok(Some(rows))
        }
    }

    pub fn put_cached_archive_entries(
        &self,
        archive_path: &str,
        rows: &[ArchiveEntryRow],
    ) -> Result<(), DbError> {
        self.put_cached_archive_entries_batch(&[(archive_path, rows)])
    }

    pub fn put_cached_archive_entries_batch(
        &self,
        batches: &[(&str, &[ArchiveEntryRow])],
    ) -> Result<(), DbError> {
        if batches.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        {
            let mut del_stmt =
                tx.prepare_cached("DELETE FROM archive_entries WHERE archive_path = ?1")?;
            let mut ins_stmt = tx.prepare_cached(
                "INSERT INTO archive_entries (
                    archive_path, archive_size, archive_mtime_sec, archive_mtime_nsec,
                    entry_path, uncompressed_size, crc32, block_offset, depth, indexed_depth
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(archive_path, entry_path) DO UPDATE SET
                     archive_size = excluded.archive_size,
                     archive_mtime_sec = excluded.archive_mtime_sec,
                     archive_mtime_nsec = excluded.archive_mtime_nsec,
                     uncompressed_size = excluded.uncompressed_size,
                     crc32 = excluded.crc32,
                     block_offset = excluded.block_offset,
                     depth = excluded.depth,
                     indexed_depth = excluded.indexed_depth",
            )?;
            for &(archive_path, rows) in batches {
                del_stmt.execute([archive_path])?;
                for row in rows {
                    ins_stmt.execute(params![
                        archive_path,
                        u64_to_i64(row.archive_size),
                        row.archive_mtime_sec,
                        i64::from(row.archive_mtime_nsec),
                        row.entry_path,
                        u64_to_i64(row.uncompressed_size),
                        i64::from(row.crc32),
                        u64_to_i64(row.block_offset),
                        i64::from(row.depth),
                        i64::from(row.indexed_depth),
                    ])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_cached_media_signature(
        &self,
        path: &str,
        mtime_ns: i64,
        size: u64,
        kind: &str,
        hash_type: &str,
        hash_bits: u16,
    ) -> Result<Option<MediaSignatureRow>, DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT path, mtime_ns, size, kind, hash_type, hash_bits, signature_blob,
                    width, height, duration_ms, codec, bitrate, exif_fields,
                    exif_timestamp, corrupt, corrupt_reason
             FROM media_signatures
             WHERE path = ?1 AND kind = ?2 AND hash_type = ?3 AND hash_bits = ?4
               AND mtime_ns = ?5 AND size = ?6",
        )?;
        let row = stmt
            .query_row(
                params![
                    path,
                    kind,
                    hash_type,
                    i64::from(hash_bits),
                    mtime_ns,
                    u64_to_i64(size),
                ],
                |row| {
                    let hash_bits_raw: i64 = row.get(5)?;
                    let width_raw: Option<i64> = row.get(7)?;
                    let height_raw: Option<i64> = row.get(8)?;
                    let duration_raw: Option<i64> = row.get(9)?;
                    let bitrate_raw: Option<i64> = row.get(11)?;
                    let exif_fields_raw: i64 = row.get(12)?;
                    let corrupt_raw: i64 = row.get(14)?;
                    Ok(MediaSignatureRow {
                        path: row.get(0)?,
                        mtime_ns: row.get(1)?,
                        size: i64_to_u64(row.get(2)?),
                        kind: row.get(3)?,
                        hash_type: row.get(4)?,
                        hash_bits: hash_bits_raw.clamp(0, i64::from(u16::MAX)) as u16,
                        signature_blob: row.get(6)?,
                        width: width_raw.map(|v| v.clamp(0, i64::from(u32::MAX)) as u32),
                        height: height_raw.map(|v| v.clamp(0, i64::from(u32::MAX)) as u32),
                        duration_ms: duration_raw.map(i64_to_u64),
                        codec: row.get(10)?,
                        bitrate: bitrate_raw.map(|v| v.clamp(0, i64::from(u32::MAX)) as u32),
                        exif_fields: exif_fields_raw.clamp(0, i64::from(u16::MAX)) as u16,
                        exif_timestamp: row.get(13)?,
                        corrupt: corrupt_raw != 0,
                        corrupt_reason: row.get(15)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_cached_media_signatures_batch(
        &self,
        keys: &[(&str, i64, u64)],
        kind: &str,
        hash_type: &str,
        hash_bits: u16,
    ) -> Result<std::collections::HashMap<String, MediaSignatureRow>, DbError> {
        let mut out = std::collections::HashMap::new();
        if keys.is_empty() {
            return Ok(out);
        }
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT path, mtime_ns, size, kind, hash_type, hash_bits, signature_blob,
                    width, height, duration_ms, codec, bitrate, exif_fields,
                    exif_timestamp, corrupt, corrupt_reason
             FROM media_signatures
             WHERE path = ?1 AND kind = ?2 AND hash_type = ?3 AND hash_bits = ?4
               AND mtime_ns = ?5 AND size = ?6",
        )?;
        for &(path, mtime_ns, size) in keys {
            if let Some(row) = stmt
                .query_row(
                    params![
                        path,
                        kind,
                        hash_type,
                        i64::from(hash_bits),
                        mtime_ns,
                        u64_to_i64(size),
                    ],
                    |row| {
                        let hash_bits_raw: i64 = row.get(5)?;
                        let width_raw: Option<i64> = row.get(7)?;
                        let height_raw: Option<i64> = row.get(8)?;
                        let duration_raw: Option<i64> = row.get(9)?;
                        let bitrate_raw: Option<i64> = row.get(11)?;
                        let exif_fields_raw: i64 = row.get(12)?;
                        let corrupt_raw: i64 = row.get(14)?;
                        Ok(MediaSignatureRow {
                            path: row.get(0)?,
                            mtime_ns: row.get(1)?,
                            size: i64_to_u64(row.get(2)?),
                            kind: row.get(3)?,
                            hash_type: row.get(4)?,
                            hash_bits: hash_bits_raw.clamp(0, i64::from(u16::MAX)) as u16,
                            signature_blob: row.get(6)?,
                            width: width_raw.map(|v| v.clamp(0, i64::from(u32::MAX)) as u32),
                            height: height_raw.map(|v| v.clamp(0, i64::from(u32::MAX)) as u32),
                            duration_ms: duration_raw.map(i64_to_u64),
                            codec: row.get(10)?,
                            bitrate: bitrate_raw.map(|v| v.clamp(0, i64::from(u32::MAX)) as u32),
                            exif_fields: exif_fields_raw.clamp(0, i64::from(u16::MAX)) as u16,
                            exif_timestamp: row.get(13)?,
                            corrupt: corrupt_raw != 0,
                            corrupt_reason: row.get(15)?,
                        })
                    },
                )
                .optional()?
            {
                out.insert(path.to_string(), row);
            }
        }
        Ok(out)
    }

    pub fn get_cached_video_duration_ms(
        &self,
        path: &str,
        mtime_ns: i64,
        size: u64,
    ) -> Result<Option<u64>, DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT duration_ms FROM media_signatures
             WHERE path = ?1 AND kind = 'video' AND mtime_ns = ?2 AND size = ?3
               AND duration_ms IS NOT NULL AND duration_ms > 0
             LIMIT 1",
        )?;
        let dur: Option<i64> = stmt
            .query_row(params![path, mtime_ns, u64_to_i64(size)], |row| row.get(0))
            .optional()?;
        Ok(dur.map(i64_to_u64))
    }

    pub fn put_cached_media_signature(&self, row: &MediaSignatureRow) -> Result<(), DbError> {
        self.put_cached_media_signatures(std::slice::from_ref(row))
    }

    pub fn put_cached_media_signatures(&self, rows: &[MediaSignatureRow]) -> Result<(), DbError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO media_signatures (
                    path, mtime_ns, size, kind, hash_type, hash_bits, signature_blob,
                    width, height, duration_ms, codec, bitrate, exif_fields,
                    exif_timestamp, corrupt, corrupt_reason
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                 ON CONFLICT(path, kind, hash_type, hash_bits) DO UPDATE SET
                     mtime_ns = excluded.mtime_ns,
                     size = excluded.size,
                     signature_blob = excluded.signature_blob,
                     width = excluded.width,
                     height = excluded.height,
                     duration_ms = excluded.duration_ms,
                     codec = excluded.codec,
                     bitrate = excluded.bitrate,
                     exif_fields = excluded.exif_fields,
                     exif_timestamp = excluded.exif_timestamp,
                     corrupt = excluded.corrupt,
                     corrupt_reason = excluded.corrupt_reason",
            )?;
            for row in rows {
                stmt.execute(params![
                    row.path,
                    row.mtime_ns,
                    u64_to_i64(row.size),
                    row.kind,
                    row.hash_type,
                    i64::from(row.hash_bits),
                    row.signature_blob,
                    row.width.map(i64::from),
                    row.height.map(i64::from),
                    row.duration_ms.map(u64_to_i64),
                    row.codec,
                    row.bitrate.map(i64::from),
                    i64::from(row.exif_fields),
                    row.exif_timestamp,
                    if row.corrupt { 1i64 } else { 0i64 },
                    row.corrupt_reason,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_cached_video_storyboard(
        &self,
        path: &str,
        mtime_ns: i128,
        size: u64,
        frames: u8,
    ) -> Result<Option<VideoStoryboard>, DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare_cached(
            "SELECT frames, duration_ms, jpeg_blob
             FROM video_storyboards
             WHERE path = ?1 AND mtime_ns = ?2 AND size = ?3 AND frames = ?4",
        )?;
        let row = stmt
            .query_row(
                params![
                    path,
                    mtime_ns.to_string(),
                    u64_to_i64(size),
                    i64::from(frames)
                ],
                |row| {
                    let frames_raw: i64 = row.get(0)?;
                    let duration_raw: i64 = row.get(1)?;
                    Ok(VideoStoryboard {
                        frames: frames_raw.clamp(0, i64::from(u8::MAX)) as u8,
                        duration_ms: i64_to_u64(duration_raw),
                        jpeg_bytes: row.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn put_cached_video_storyboard(
        &self,
        path: &str,
        mtime_ns: i128,
        size: u64,
        sb: &VideoStoryboard,
    ) -> Result<(), DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute(
            "INSERT INTO video_storyboards (path, mtime_ns, size, frames, duration_ms, jpeg_blob)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(path) DO UPDATE SET
                 mtime_ns = excluded.mtime_ns,
                 size = excluded.size,
                 frames = excluded.frames,
                 duration_ms = excluded.duration_ms,
                 jpeg_blob = excluded.jpeg_blob",
            params![
                path,
                mtime_ns.to_string(),
                u64_to_i64(size),
                i64::from(sb.frames),
                u64_to_i64(sb.duration_ms),
                sb.jpeg_bytes,
            ],
        )?;
        Ok(())
    }

    pub fn invalidate_path_prefix(&self, prefix: &str) -> Result<u64, DbError> {
        if prefix.is_empty() {
            return Ok(0);
        }
        self.invalidate_path_prefixes(&[prefix.to_string()])
    }

    pub fn invalidate_path_prefixes(&self, prefixes: &[String]) -> Result<u64, DbError> {
        if prefixes.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        let mut total_deleted = 0usize;
        {
            let mut del_hashes = tx.prepare_cached(
                "DELETE FROM file_hashes WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
            )?;
            let mut del_archives = tx.prepare_cached(
                "DELETE FROM archive_entries WHERE archive_path = ?1 OR (archive_path >= ?2 AND archive_path < ?3)",
            )?;
            let mut del_media = tx.prepare_cached(
                "DELETE FROM media_signatures WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
            )?;
            let mut del_storyboards = tx.prepare_cached(
                "DELETE FROM video_storyboards WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
            )?;
            for prefix in prefixes {
                if prefix.is_empty() {
                    continue;
                }
                let clean = if prefix.bytes().all(|b| b == b'/') {
                    "/"
                } else {
                    prefix.trim_end_matches('/')
                };
                // Byte-range [clean + "/", clean + "0") covers children under clean without LIKE wildcard hazards
                // because ASCII '/' (0x2F) immediately precedes '0' (0x30).
                let (child_start, child_end) = if clean == "/" {
                    ("/".to_string(), "0".to_string())
                } else {
                    (format!("{clean}/"), format!("{clean}0"))
                };
                total_deleted += del_hashes.execute(params![clean, child_start, child_end])?;
                total_deleted += del_archives.execute(params![clean, child_start, child_end])?;
                total_deleted += del_media.execute(params![clean, child_start, child_end])?;
                total_deleted += del_storyboards.execute(params![clean, child_start, child_end])?;
            }
        }
        tx.commit()?;
        Ok(total_deleted as u64)
    }

    pub fn append_journal(&self, entry: &JournalEntry) -> Result<i64, DbError> {
        let created_at = if entry.created_at.is_empty() {
            now_rfc3339()
        } else {
            entry.created_at.clone()
        };
        let dry_run_int: i64 = if entry.dry_run { 1 } else { 0 };
        let conn = self.conn.lock().expect("database mutex poisoned");
        conn.execute(
            "INSERT INTO remediation_journal (
                created_at, action, dry_run, group_id, keeper_path, target_path,
                dest_path, logical_bytes, physical_freed_bytes, status, error
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                created_at,
                entry.action,
                dry_run_int,
                entry.group_id,
                entry.keeper_path,
                entry.target_path,
                entry.dest_path,
                u64_to_i64(entry.logical_bytes),
                u64_to_i64(entry.physical_freed_bytes),
                entry.status,
                entry.error,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_journal(&self, limit: usize) -> Result<Vec<JournalEntry>, DbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, created_at, action, dry_run, group_id, keeper_path, target_path,
                    dest_path, logical_bytes, physical_freed_bytes, status, error
             FROM remediation_journal
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([normalize_limit(limit)], |row| {
            let dry_run_int: i64 = row.get(3)?;
            Ok(JournalEntry {
                id: Some(row.get(0)?),
                created_at: row.get(1)?,
                action: row.get(2)?,
                dry_run: dry_run_int != 0,
                group_id: row.get(4)?,
                keeper_path: row.get(5)?,
                target_path: row.get(6)?,
                dest_path: row.get(7)?,
                logical_bytes: i64_to_u64(row.get(8)?),
                physical_freed_bytes: i64_to_u64(row.get(9)?),
                status: row.get(10)?,
                error: row.get(11)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Arc;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::*;
    use crate::models::{
        AccessError, AlertConfig, BloatCategory, BloatEntry, BloatReport, BtrfsInfo, ExtensionStat,
        SharedFolder, VolumeInfo,
    };
    use crate::tree::{ArenaNode, DirCounts, NodeId, ScanTree, ScanTreeBuilder};

    fn build_sample_tree(children: &[(&str, bool, u64, i64)]) -> ScanTree {
        let mut b = ScanTreeBuilder::default();
        let root_id = NodeId(0);
        let (r_off, r_len) = b.push_name(b"media");
        let total: u64 = children.iter().map(|(_, _, sz, _)| *sz).sum();
        let file_count = children.iter().filter(|(_, is_dir, _, _)| !*is_dir).count() as u64;
        let dir_count = children.iter().filter(|(_, is_dir, _, _)| *is_dir).count() as u64;
        b.nodes.push(ArenaNode::new(
            true,
            total,
            total,
            100,
            0,
            1,
            0,
            r_off,
            r_len,
            NodeId::NONE,
            false,
            false,
            false,
            false,
        ));
        b.dir_counts.insert(
            root_id.0,
            DirCounts {
                files: file_count,
                dirs: dir_count,
            },
        );
        for (idx, (name, is_dir, sz, mtime)) in children.iter().enumerate() {
            let cid = NodeId(b.nodes.len() as u32);
            let (off, len) = b.push_name(name.as_bytes());
            b.nodes.push(ArenaNode::new(
                *is_dir,
                *sz,
                *sz,
                *mtime,
                0,
                (idx + 2) as u64,
                0,
                off,
                len,
                root_id,
                false,
                false,
                false,
                false,
            ));
            if *is_dir {
                let (s_off, s_len) = b.push_name(b"item.bin");
                b.nodes.push(ArenaNode::new(
                    false,
                    *sz,
                    *sz,
                    *mtime,
                    0,
                    (idx + 100) as u64,
                    0,
                    s_off,
                    s_len,
                    cid,
                    false,
                    false,
                    false,
                    false,
                ));
                b.dir_counts.insert(cid.0, DirCounts { files: 1, dirs: 0 });
            }
        }
        b.finish()
    }

    fn make_sample_snapshot(
        id: &str,
        created_at: &str,
        root_path: &str,
        tree: ScanTree,
    ) -> ScanSnapshot {
        let total_bytes = if tree.is_empty() {
            0
        } else {
            tree.node(tree.root_id()).size
        };
        let counts = if tree.is_empty() {
            DirCounts::default()
        } else {
            tree.dir_counts(tree.root_id())
        };
        ScanSnapshot {
            id: id.to_string(),
            created_at: created_at.to_string(),
            volume_path: "/volume1".to_string(),
            root_path: root_path.to_string(),
            total_bytes,
            total_allocated: total_bytes,
            total_files: counts.files,
            total_dirs: counts.dirs,
            duration_secs: 0.42,
            recycle_bytes: 128,
            syno_meta_bytes: 64,
            hardlink_saved_bytes: 512,
            inaccessible_dirs: 1,
            access_errors: vec![AccessError {
                path: format!("{root_path}/secret"),
                error: "permission denied".to_string(),
            }],
            extensions: vec![ExtensionStat {
                ext: ".mkv".to_string(),
                size: total_bytes,
                allocated: total_bytes,
                count: counts.files.max(1),
                percentage: 100.0,
            }],
            volume_info: Some(VolumeInfo {
                id: "volume1".to_string(),
                name: "Volume 1".to_string(),
                mount_path: "/volume1".to_string(),
                total_bytes: 10_000,
                used_bytes: 5_000,
                free_bytes: 5_000,
                percent_used: 50.0,
                filesystem_type: "btrfs".to_string(),
                is_synology: true,
                shares: vec![SharedFolder {
                    name: "media".to_string(),
                    path: "/volume1/media".to_string(),
                    is_recycle: false,
                }],
            }),
            btrfs_info: Some(BtrfsInfo {
                is_btrfs: true,
                mount_point: "/volume1".to_string(),
                mount_options: "rw,compress=zstd:1".to_string(),
                compression: "zstd".to_string(),
                subvolume: "@".to_string(),
                unaccounted_gap: 1024,
            }),
            bloat_report: BloatReport {
                entries: vec![BloatEntry {
                    category: BloatCategory::RecycleBin,
                    logical_bytes: 128,
                    allocated_bytes: 4096,
                    file_count: 1,
                    paths: vec![format!("{root_path}/#recycle")],
                }],
                stale_bytes: 2048,
                stale_files: 3,
                stale_access_days: 365,
            },
            tree: Arc::new(tree),
        }
    }

    #[test]
    fn snapshot_round_trip_preserves_tree_bloat_top_children_and_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path()).unwrap();

        let tree =
            build_sample_tree(&[("movies", true, 4096, 100), ("notes.txt", false, 512, 100)]);
        let snap = make_sample_snapshot("snap-1", "2026-12-03T18:00:00Z", "/volume1/media", tree);

        let saved_id = db.save_snapshot(&snap).unwrap();
        assert_eq!(saved_id, "snap-1");

        let loaded = db.get_snapshot("snap-1").unwrap();
        assert_eq!(loaded.id, "snap-1");
        assert_eq!(loaded.total_bytes, 4608);
        assert_eq!(loaded.recycle_bytes, 128);
        assert_eq!(loaded.syno_meta_bytes, 64);
        assert_eq!(loaded.hardlink_saved_bytes, 512);
        assert_eq!(loaded.inaccessible_dirs, 1);
        assert_eq!(loaded.access_errors.len(), 1);
        assert_eq!(loaded.extensions.len(), 1);
        assert_eq!(loaded.extensions[0].ext, ".mkv");
        assert_eq!(
            loaded.volume_info.as_ref().unwrap().filesystem_type,
            "btrfs"
        );
        assert_eq!(loaded.btrfs_info.as_ref().unwrap().compression, "zstd");
        assert_eq!(
            loaded
                .bloat_report
                .get(BloatCategory::RecycleBin)
                .unwrap()
                .allocated_bytes,
            4096
        );
        assert_eq!(loaded.bloat_report.stale_bytes, 2048);
        assert_eq!(loaded.tree.len(), snap.tree.len());
        assert_eq!(loaded.tree.children(loaded.tree.root_id()).len(), 2);

        let summaries = db.list_snapshots(10).unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].top_children.len(), 1);
        assert_eq!(summaries[0].top_children[0].name, "movies");
        assert_eq!(summaries[0].top_children[0].size, 4096);
    }

    #[test]
    fn snapshot_delete_latest_for_root_and_prune_retention() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path()).unwrap();

        for i in 0..5 {
            let ts = format!("2026-12-03T1{i}:00:00Z");
            let tree = build_sample_tree(&[("sub", true, (i + 1) as u64 * 100, 100)]);
            let snap = make_sample_snapshot(&format!("s-{i}"), &ts, "/volume1/media", tree);
            db.save_snapshot(&snap).unwrap();
        }
        let other = make_sample_snapshot(
            "other-1",
            "2026-12-03T19:00:00Z",
            "/volume1/docs",
            build_sample_tree(&[("doc.pdf", false, 50, 100)]),
        );
        db.save_snapshot(&other).unwrap();

        let latest_media = db
            .latest_snapshot_for_root("/volume1/media")
            .unwrap()
            .unwrap();
        assert_eq!(latest_media.id, "s-4");
        assert!(
            db.latest_snapshot_for_root("/volume1/missing")
                .unwrap()
                .is_none()
        );

        db.delete_snapshot("other-1").unwrap();
        assert!(matches!(
            db.get_snapshot("other-1"),
            Err(DbError::NotFound(_))
        ));

        let pruned = db.prune_retention(0, 2).unwrap();
        assert_eq!(pruned, 3);
        let remaining = db.list_snapshots(10).unwrap();
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].id, "s-4");
        assert_eq!(remaining[1].id, "s-3");

        // Age-based pruning removes ancient timestamps while keeping recent ones.
        let ancient = make_sample_snapshot(
            "ancient",
            "2000-01-01T00:00:00Z",
            "/volume1/media",
            build_sample_tree(&[("old.bin", false, 10, 10)]),
        );
        db.save_snapshot(&ancient).unwrap();
        let aged_out = db.prune_retention(30, 0).unwrap();
        assert_eq!(aged_out, 1);
        assert!(matches!(
            db.get_snapshot("ancient"),
            Err(DbError::NotFound(_))
        ));
    }

    #[test]
    fn compare_snapshots_persisted_in_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path()).unwrap();

        let s1 = make_sample_snapshot(
            "b1",
            "2026-12-03T10:00:00Z",
            "/volume1/media",
            build_sample_tree(&[("a.mkv", false, 100, 10), ("b.mkv", false, 200, 10)]),
        );
        let s2 = make_sample_snapshot(
            "t1",
            "2026-12-03T11:00:00Z",
            "/volume1/media",
            build_sample_tree(&[("b.mkv", false, 250, 20), ("c.mkv", false, 300, 20)]),
        );
        db.save_snapshot(&s1).unwrap();
        db.save_snapshot(&s2).unwrap();

        let cmp = db.compare_snapshots("b1", "t1").unwrap();
        assert_eq!(cmp.net_bytes_diff, 250);
        assert_eq!(cmp.created_count, 1);
        assert_eq!(cmp.deleted_count, 1);
        assert_eq!(cmp.modified_count, 1);
        assert_eq!(cmp.created_files[0].name, "c.mkv");
        assert_eq!(cmp.deleted_files[0].name, "a.mkv");
        assert_eq!(cmp.modified_files[0].name, "b.mkv");
    }

    #[test]
    fn opens_and_migrates_legacy_v120_sqlite_schema_and_settings() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_db_path = dir.path().join("syndirstat.db");

        {
            let conn = Connection::open(&legacy_db_path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE snapshots (
                    id TEXT PRIMARY KEY,
                    created_at DATETIME NOT NULL,
                    volume_path TEXT NOT NULL,
                    root_path TEXT NOT NULL,
                    total_bytes INTEGER NOT NULL,
                    total_allocated INTEGER NOT NULL,
                    total_files INTEGER NOT NULL,
                    total_dirs INTEGER NOT NULL,
                    duration_secs REAL NOT NULL,
                    extensions_json TEXT,
                    volume_info_json TEXT,
                    meta_json TEXT,
                    tree_gzip BLOB NOT NULL
                );
                CREATE TABLE settings (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );
                CREATE TABLE schedules (
                    id TEXT PRIMARY KEY,
                    path TEXT NOT NULL,
                    frequency TEXT NOT NULL,
                    hour INTEGER NOT NULL DEFAULT 3,
                    minute INTEGER NOT NULL DEFAULT 0,
                    weekday INTEGER NOT NULL DEFAULT 0,
                    enabled INTEGER NOT NULL DEFAULT 1,
                    last_run_at TEXT DEFAULT '',
                    next_run_at TEXT DEFAULT '',
                    last_status TEXT DEFAULT '',
                    last_error TEXT DEFAULT '',
                    created_at TEXT NOT NULL
                );
                "#,
            )
            .unwrap();

            let legacy_tree = br#"{"name":"media","is_dir":true,"size":1024,"allocated":4096,"mtime":1700000000,"files":1,"dirs":0,"children":[{"name":"old.mkv","is_dir":false,"size":1024,"allocated":4096,"mtime":1700000000,"ext":".mkv"}]}"#;
            let mut gz = Vec::new();
            {
                let mut enc = GzEncoder::new(&mut gz, Compression::fast());
                enc.write_all(legacy_tree).unwrap();
                enc.finish().unwrap();
            }
            conn.execute(
                "INSERT INTO snapshots (id, created_at, volume_path, root_path, total_bytes, total_allocated, total_files, total_dirs, duration_secs, extensions_json, volume_info_json, meta_json, tree_gzip) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    "legacy-1",
                    "2026-11-01T12:00:00Z",
                    "/volume1",
                    "/volume1/media",
                    1024i64,
                    4096i64,
                    1i64,
                    0i64,
                    1.25f64,
                    r#"[{"ext":".mkv","size":1024,"allocated":4096,"count":1,"percentage":100.0}]"#,
                    "",
                    r#"{"recycle_bytes":0,"syno_meta_bytes":0,"hardlink_saved_bytes":0,"inaccessible_dirs":0,"top_children":[{"name":"sub","size":1024,"allocated":4096}]}"#,
                    gz,
                ],
            )
            .unwrap();

            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('app_settings', ?1)",
                [r#"{"retention_days":45,"max_snapshots":15,"theme":"light","treemap_shading":"flat","treemap_color_by":"depth","min_rect_size":12,"skip_snapshots":true,"one_filesystem":true}"#],
            )
            .unwrap();

            conn.execute(
                "INSERT INTO schedules (id, path, frequency, hour, minute, weekday, enabled, created_at) VALUES ('sched-1', '/volume1/media', 'daily', 4, 15, 0, 1, '2026-11-01T12:00:00Z')",
                [],
            )
            .unwrap();
        }

        let db = Database::new(dir.path()).unwrap();
        drop(db);
        let db = Database::new(dir.path()).unwrap();

        let snap = db.get_snapshot("legacy-1").unwrap();
        assert_eq!(snap.root_path, "/volume1/media");
        assert_eq!(snap.total_bytes, 1024);
        assert!(snap.bloat_report.entries.is_empty());
        assert_eq!(snap.tree.children(snap.tree.root_id()).len(), 1);

        let settings = db.get_settings().unwrap();
        assert_eq!(settings.retention_days, 45);
        assert_eq!(settings.theme, "light");
        assert!(settings.scan_dsm_internals);
        assert_eq!(settings.stale_access_days, 365);

        let scheds = db.list_schedules().unwrap();
        assert_eq!(scheds.len(), 1);
        assert_eq!(scheds[0].id, "sched-1");
        assert!(scheds[0].enabled);
    }

    #[test]
    fn schedules_settings_and_kv_crud() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path()).unwrap();

        let defaults = db.get_settings().unwrap();
        assert_eq!(defaults.retention_days, 30);
        assert!(defaults.scan_dsm_internals);
        assert_eq!(defaults.stale_access_days, 365);

        let updated = AppSettings {
            retention_days: 60,
            max_snapshots: 40,
            theme: "light".to_string(),
            treemap_shading: "flat".to_string(),
            treemap_color_by: "class".to_string(),
            min_rect_size: 16,
            skip_snapshots: false,
            one_filesystem: false,
            scan_dsm_internals: false,
            stale_access_days: 180,
            exclude_patterns: vec!["node_modules".to_string()],
            alerts: AlertConfig {
                webhook_url: "https://hooks.example.test/x".to_string(),
                volume_percent_threshold: 85,
                growth_gb_threshold: 25,
            },
        };
        db.save_settings(&updated).unwrap();
        assert_eq!(db.get_settings().unwrap(), updated);

        // Corrupt JSON falls back gracefully to defaults.
        db.set_kv("app_settings", "{not-json").unwrap();
        assert_eq!(db.get_settings().unwrap(), AppSettings::default());

        assert_eq!(db.get_kv("access_auth").unwrap(), None);
        db.set_kv("access_auth", "secret").unwrap();
        assert_eq!(
            db.get_kv("access_auth").unwrap(),
            Some("secret".to_string())
        );
        db.set_kv("access_auth", "updated").unwrap();
        assert_eq!(
            db.get_kv("access_auth").unwrap(),
            Some("updated".to_string())
        );
        db.delete_kv("access_auth").unwrap();
        assert_eq!(db.get_kv("access_auth").unwrap(), None);

        let mut sched = ScanSchedule {
            path: "/volume1/media".to_string(),
            frequency: "weekly".to_string(),
            hour: 2,
            minute: 30,
            weekday: 1,
            enabled: true,
            ..ScanSchedule::default()
        };
        db.save_schedule(&mut sched).unwrap();
        assert!(!sched.id.is_empty());
        assert!(!sched.created_at.is_empty());

        let loaded = db.get_schedule(&sched.id).unwrap();
        assert_eq!(loaded.frequency, "weekly");
        assert!(loaded.enabled);

        sched.last_status = "ok".to_string();
        db.save_schedule(&mut sched).unwrap();
        assert_eq!(db.list_schedules().unwrap()[0].last_status, "ok");

        db.delete_schedule(&sched.id).unwrap();
        assert!(matches!(
            db.get_schedule(&sched.id),
            Err(DbError::NotFound(_))
        ));
    }

    #[test]
    fn cached_hashes_hit_miss_and_prefix_invalidation_preserves_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path()).unwrap();

        db.put_cached_hashes(&[]).unwrap();

        let rows = vec![
            CachedHashRow {
                path: "/vol/a/file.bin".to_string(),
                size: 1024,
                mtime_sec: 1_700_000_000,
                mtime_nsec: 123_456,
                algo: "blake3".to_string(),
                digest: "deadbeef".to_string(),
            },
            CachedHashRow {
                path: "/vol/a".to_string(),
                size: 64,
                mtime_sec: 1_700_000_000,
                mtime_nsec: 0,
                algo: "blake3".to_string(),
                digest: "exactpath".to_string(),
            },
            CachedHashRow {
                path: "/vol/ab/file.bin".to_string(),
                size: 1024,
                mtime_sec: 1_700_000_000,
                mtime_nsec: 123_456,
                algo: "blake3".to_string(),
                digest: "cafebabe".to_string(),
            },
            CachedHashRow {
                path: "/vol/a%/wild.bin".to_string(),
                size: 512,
                mtime_sec: 1_700_000_000,
                mtime_nsec: 0,
                algo: "blake3".to_string(),
                digest: "percentdir".to_string(),
            },
            CachedHashRow {
                path: "/vol/a_b/other.bin".to_string(),
                size: 512,
                mtime_sec: 1_700_000_000,
                mtime_nsec: 0,
                algo: "blake3".to_string(),
                digest: "underscoredir".to_string(),
            },
        ];
        db.put_cached_hashes(&rows).unwrap();

        assert_eq!(
            db.get_cached_hash("/vol/a/file.bin", 1024, 1_700_000_000, 123_456, "blake3")
                .unwrap(),
            Some("deadbeef".to_string())
        );
        assert_eq!(
            db.get_cached_hash("/vol/a/file.bin", 1024, 1_700_000_000, 999_999, "blake3")
                .unwrap(),
            None
        );
        assert_eq!(
            db.get_cached_hash("/vol/a/file.bin", 1024, 1_700_000_000, 123_456, "sha256")
                .unwrap(),
            None
        );

        let cleared = db.invalidate_path_prefix("/vol/a/").unwrap();
        assert_eq!(cleared, 2);
        assert_eq!(
            db.get_cached_hash("/vol/a/file.bin", 1024, 1_700_000_000, 123_456, "blake3")
                .unwrap(),
            None
        );
        assert_eq!(
            db.get_cached_hash("/vol/a", 64, 1_700_000_000, 0, "blake3")
                .unwrap(),
            None
        );
        assert_eq!(
            db.get_cached_hash("/vol/ab/file.bin", 1024, 1_700_000_000, 123_456, "blake3")
                .unwrap(),
            Some("cafebabe".to_string())
        );

        let cleared_pct = db.invalidate_path_prefix("/vol/a%").unwrap();
        assert_eq!(cleared_pct, 1);
        assert_eq!(
            db.get_cached_hash("/vol/a_b/other.bin", 512, 1_700_000_000, 0, "blake3")
                .unwrap(),
            Some("underscoredir".to_string())
        );

        assert_eq!(db.invalidate_path_prefix("/").unwrap(), 2);
        assert_eq!(
            db.get_cached_hash("/vol/ab/file.bin", 1024, 1_700_000_000, 123_456, "blake3")
                .unwrap(),
            None
        );
    }

    #[test]
    fn journal_appends_and_lists_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path()).unwrap();

        let e1 = JournalEntry {
            id: None,
            created_at: "2026-12-03T18:00:00Z".to_string(),
            action: "recycle".to_string(),
            dry_run: true,
            group_id: "g1".to_string(),
            keeper_path: "/volume1/photo/a.jpg".to_string(),
            target_path: "/volume1/Downloads/a.jpg".to_string(),
            dest_path: Some("/volume1/Downloads/#recycle/a.jpg".to_string()),
            logical_bytes: 4096,
            physical_freed_bytes: 0,
            status: "dry_run".to_string(),
            error: None,
        };
        let e2 = JournalEntry {
            id: None,
            created_at: "2026-12-03T18:00:01Z".to_string(),
            action: "reflink".to_string(),
            dry_run: false,
            group_id: "g2".to_string(),
            keeper_path: "/volume1/photo/b.jpg".to_string(),
            target_path: "/volume1/backup/b.jpg".to_string(),
            dest_path: None,
            logical_bytes: 8192,
            physical_freed_bytes: 8192,
            status: "ok".to_string(),
            error: None,
        };

        let id1 = db.append_journal(&e1).unwrap();
        let id2 = db.append_journal(&e2).unwrap();
        assert!(id2 > id1);

        let entries = db.list_journal(10).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, Some(id2));
        assert_eq!(entries[0].action, "reflink");
        assert!(!entries[0].dry_run);
        assert_eq!(entries[0].physical_freed_bytes, 8192);
        assert_eq!(entries[1].id, Some(id1));
        assert_eq!(entries[1].action, "recycle");
        assert!(entries[1].dry_run);
        assert_eq!(
            entries[1].dest_path.as_deref(),
            Some("/volume1/Downloads/#recycle/a.jpg")
        );
    }

    #[test]
    fn wal_mode_enabled_and_new_unchecked_for_test_works() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new_unchecked_for_test(dir.path()).unwrap();
        assert_eq!(db.db_path(), dir.path().join("syndirstat.db"));
        let mode: String = {
            let conn = db.conn.lock().unwrap();
            conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(mode.to_ascii_lowercase(), "wal");
    }

    #[test]
    fn archive_entries_cache_hit_miss_replace_and_prefix_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new_unchecked_for_test(dir.path()).unwrap();

        assert_eq!(
            db.get_cached_archive_entries("/vol/a/backup.tar.gz", 500, 1_700_000_000, 10)
                .unwrap(),
            None
        );

        let rows_a = vec![
            ArchiveEntryRow {
                archive_path: "/vol/a/backup.tar.gz".to_string(),
                archive_size: 500,
                archive_mtime_sec: 1_700_000_000,
                archive_mtime_nsec: 10,
                entry_path: "photos/one.jpg".to_string(),
                uncompressed_size: 70_000,
                crc32: 0xDEAD_BEEF,
                block_offset: 512,
                depth: 0,
                indexed_depth: 1,
            },
            ArchiveEntryRow {
                archive_path: "/vol/a/backup.tar.gz".to_string(),
                archive_size: 500,
                archive_mtime_sec: 1_700_000_000,
                archive_mtime_nsec: 10,
                entry_path: "nested.zip::two.jpg".to_string(),
                uncompressed_size: 80_000,
                crc32: 0xCAFE_BABE,
                block_offset: 4096,
                depth: 1,
                indexed_depth: 1,
            },
        ];
        db.put_cached_archive_entries("/vol/a/backup.tar.gz", &rows_a)
            .unwrap();

        let rows_ab = vec![ArchiveEntryRow {
            archive_path: "/vol/ab/other.tar.gz".to_string(),
            archive_size: 900,
            archive_mtime_sec: 1_700_000_100,
            archive_mtime_nsec: 0,
            entry_path: "keep.bin".to_string(),
            uncompressed_size: 90_000,
            crc32: 0x1234_5678,
            block_offset: 512,
            depth: 0,
            indexed_depth: 0,
        }];
        db.put_cached_archive_entries("/vol/ab/other.tar.gz", &rows_ab)
            .unwrap();

        let hit = db
            .get_cached_archive_entries("/vol/a/backup.tar.gz", 500, 1_700_000_000, 10)
            .unwrap()
            .unwrap();
        assert_eq!(hit, rows_a);

        // Mtime or size mismatch misses cleanly.
        assert_eq!(
            db.get_cached_archive_entries("/vol/a/backup.tar.gz", 501, 1_700_000_000, 10)
                .unwrap(),
            None
        );
        assert_eq!(
            db.get_cached_archive_entries("/vol/a/backup.tar.gz", 500, 1_700_000_000, 11)
                .unwrap(),
            None
        );

        // Prefix invalidation removes /vol/a/* while preserving /vol/ab/*.
        let cleared = db.invalidate_path_prefix("/vol/a").unwrap();
        assert_eq!(cleared, 2);
        assert_eq!(
            db.get_cached_archive_entries("/vol/a/backup.tar.gz", 500, 1_700_000_000, 10)
                .unwrap(),
            None
        );
        assert_eq!(
            db.get_cached_archive_entries("/vol/ab/other.tar.gz", 900, 1_700_000_100, 0)
                .unwrap(),
            Some(rows_ab)
        );
    }

    #[test]
    fn media_signatures_cache_hit_miss_and_prefix_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new_unchecked_for_test(dir.path()).unwrap();

        let row_a = MediaSignatureRow {
            path: "/vol/photos/a.jpg".to_string(),
            mtime_ns: 1_700_000_000_123_456_789,
            size: 12_345,
            kind: "image".to_string(),
            hash_type: "p_hash".to_string(),
            hash_bits: 256,
            signature_blob: vec![1, 2, 3, 4],
            width: Some(1920),
            height: Some(1080),
            duration_ms: None,
            codec: Some("jpeg".to_string()),
            bitrate: None,
            exif_fields: 18,
            exif_timestamp: Some(1_700_000_000),
            corrupt: false,
            corrupt_reason: None,
        };
        let row_ab = MediaSignatureRow {
            path: "/vol/photos_backup/b.jpg".to_string(),
            mtime_ns: 1_700_000_000_000_000_000,
            size: 54_321,
            kind: "image".to_string(),
            hash_type: "p_hash".to_string(),
            hash_bits: 256,
            signature_blob: vec![5, 6, 7, 8],
            width: Some(800),
            height: Some(600),
            duration_ms: None,
            codec: Some("jpeg".to_string()),
            bitrate: None,
            exif_fields: 0,
            exif_timestamp: None,
            corrupt: true,
            corrupt_reason: Some("truncated JPEG (missing EOI)".to_string()),
        };

        db.put_cached_media_signature(&row_a).unwrap();
        db.put_cached_media_signature(&row_ab).unwrap();

        let hit = db
            .get_cached_media_signature(
                "/vol/photos/a.jpg",
                1_700_000_000_123_456_789,
                12_345,
                "image",
                "p_hash",
                256,
            )
            .unwrap();
        assert_eq!(hit, Some(row_a.clone()));

        // Mtime, size, hash_type, or hash_bits mismatch misses cleanly.
        assert_eq!(
            db.get_cached_media_signature(
                "/vol/photos/a.jpg",
                1_700_000_000_000_000_000,
                12_345,
                "image",
                "p_hash",
                256,
            )
            .unwrap(),
            None
        );
        assert_eq!(
            db.get_cached_media_signature(
                "/vol/photos/a.jpg",
                1_700_000_000_123_456_789,
                99_999,
                "image",
                "p_hash",
                256,
            )
            .unwrap(),
            None
        );
        assert_eq!(
            db.get_cached_media_signature(
                "/vol/photos/a.jpg",
                1_700_000_000_123_456_789,
                12_345,
                "image",
                "p_hash",
                64,
            )
            .unwrap(),
            None
        );

        let cleared = db.invalidate_path_prefix("/vol/photos").unwrap();
        assert_eq!(cleared, 1);
        assert_eq!(
            db.get_cached_media_signature(
                "/vol/photos/a.jpg",
                1_700_000_000_123_456_789,
                12_345,
                "image",
                "p_hash",
                256,
            )
            .unwrap(),
            None
        );
        assert_eq!(
            db.get_cached_media_signature(
                "/vol/photos_backup/b.jpg",
                1_700_000_000_000_000_000,
                54_321,
                "image",
                "p_hash",
                256,
            )
            .unwrap(),
            Some(row_ab)
        );
    }

    #[test]
    fn migrates_v30_schedules_and_caches_video_storyboards_with_prefix_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("syndirstat.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schedules (
                    id TEXT PRIMARY KEY,
                    path TEXT NOT NULL,
                    frequency TEXT NOT NULL,
                    hour INTEGER NOT NULL DEFAULT 3,
                    minute INTEGER NOT NULL DEFAULT 0,
                    weekday INTEGER NOT NULL DEFAULT 0,
                    enabled INTEGER NOT NULL DEFAULT 1,
                    last_run_at TEXT DEFAULT '',
                    next_run_at TEXT DEFAULT '',
                    last_status TEXT DEFAULT '',
                    last_error TEXT DEFAULT '',
                    created_at TEXT NOT NULL
                );
                INSERT INTO schedules (
                    id, path, frequency, hour, minute, weekday, enabled,
                    last_run_at, next_run_at, last_status, last_error, created_at
                ) VALUES (
                    'sched-v30', '/volume1/photos', 'daily', 3, 15, 0, 1,
                    '2026-12-01T03:15:00Z', '2026-12-02T03:15:00Z', 'ok', '', '2026-12-01T00:00:00Z'
                );",
            )
            .unwrap();
        }

        let db = Database::new_unchecked_for_test(dir.path()).unwrap();
        let existing = db.get_schedule("sched-v30").unwrap();
        assert_eq!(existing.path, "/volume1/photos");
        assert_eq!(existing.last_status, "ok");
        assert_eq!(existing.auto_dedupe_mode, None);
        assert!((existing.dedupe_alert_gb - 0.0).abs() < f64::EPSILON);
        assert_eq!(existing.last_dedupe_groups, None);
        assert_eq!(existing.last_dedupe_reclaimable_bytes, None);
        assert_eq!(existing.last_dedupe_at, None);
        assert!(existing.last_dedupe_note.is_empty());

        let mut sched = ScanSchedule {
            path: "/volume1/media".to_string(),
            frequency: "weekly".to_string(),
            hour: 4,
            minute: 30,
            weekday: 2,
            enabled: true,
            auto_dedupe_mode: Some(crate::models::DedupeMode::Image),
            dedupe_alert_gb: 12.5,
            last_dedupe_groups: Some(7),
            last_dedupe_reclaimable_bytes: Some(4_200_000_000),
            last_dedupe_at: Some("2026-12-09T04:45:00Z".to_string()),
            last_dedupe_note: "completed with 1 warning".to_string(),
            ..Default::default()
        };
        db.save_schedule(&mut sched).unwrap();
        let round_trip = db.get_schedule(&sched.id).unwrap();
        assert_eq!(
            round_trip.auto_dedupe_mode,
            Some(crate::models::DedupeMode::Image)
        );
        assert!((round_trip.dedupe_alert_gb - 12.5).abs() < f64::EPSILON);
        assert_eq!(round_trip.last_dedupe_groups, Some(7));
        assert_eq!(
            round_trip.last_dedupe_reclaimable_bytes,
            Some(4_200_000_000)
        );
        assert_eq!(
            round_trip.last_dedupe_at.as_deref(),
            Some("2026-12-09T04:45:00Z")
        );
        assert_eq!(round_trip.last_dedupe_note, "completed with 1 warning");

        let sb_a = crate::models::VideoStoryboard {
            frames: 5,
            duration_ms: 42_500,
            jpeg_bytes: vec![0xFF, 0xD8, 0x01, 0x02, 0xFF, 0xD9],
        };
        let sb_other = crate::models::VideoStoryboard {
            frames: 5,
            duration_ms: 15_000,
            jpeg_bytes: vec![0xFF, 0xD8, 0x03, 0x04, 0xFF, 0xD9],
        };
        let mtime_a: i128 = 1_700_000_000_123_456_789;
        let mtime_other: i128 = 1_700_000_000_987_654_321;

        assert_eq!(
            db.get_cached_video_storyboard("/vol/videos/a.mp4", mtime_a, 9_000_000, 5)
                .unwrap(),
            None
        );
        db.put_cached_video_storyboard("/vol/videos/a.mp4", mtime_a, 9_000_000, &sb_a)
            .unwrap();
        db.put_cached_video_storyboard(
            "/vol/videos_other/b.mp4",
            mtime_other,
            5_000_000,
            &sb_other,
        )
        .unwrap();

        assert_eq!(
            db.get_cached_video_storyboard("/vol/videos/a.mp4", mtime_a, 9_000_000, 5)
                .unwrap(),
            Some(sb_a.clone())
        );
        assert_eq!(
            db.get_cached_video_storyboard("/vol/videos/a.mp4", mtime_a + 1, 9_000_000, 5)
                .unwrap(),
            None
        );
        assert_eq!(
            db.get_cached_video_storyboard("/vol/videos/a.mp4", mtime_a, 9_000_001, 5)
                .unwrap(),
            None
        );
        assert_eq!(
            db.get_cached_video_storyboard("/vol/videos/a.mp4", mtime_a, 9_000_000, 4)
                .unwrap(),
            None
        );

        let cleared = db.invalidate_path_prefix("/vol/videos").unwrap();
        assert_eq!(cleared, 1);
        assert_eq!(
            db.get_cached_video_storyboard("/vol/videos/a.mp4", mtime_a, 9_000_000, 5)
                .unwrap(),
            None
        );
        assert_eq!(
            db.get_cached_video_storyboard("/vol/videos_other/b.mp4", mtime_other, 5_000_000, 5)
                .unwrap(),
            Some(sb_other)
        );
    }

    #[test]
    fn batch_cache_lookups_duration_query_and_multi_prefix_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new_unchecked_for_test(dir.path()).unwrap();

        db.put_cached_hashes(&[
            CachedHashRow {
                path: "/vol/a/one.bin".into(),
                size: 100,
                mtime_sec: 10,
                mtime_nsec: 1,
                algo: "blake3".into(),
                digest: "aaa".into(),
            },
            CachedHashRow {
                path: "/vol/b/two.bin".into(),
                size: 200,
                mtime_sec: 20,
                mtime_nsec: 2,
                algo: "blake3".into(),
                digest: "bbb".into(),
            },
        ])
        .unwrap();

        let hits = db
            .get_cached_hashes_batch(
                &[
                    ("/vol/a/one.bin", 100, 10, 1),
                    ("/vol/b/two.bin", 200, 20, 2),
                    ("/vol/b/two.bin", 999, 20, 2),
                ],
                "blake3",
            )
            .unwrap();
        assert_eq!(hits.get("/vol/a/one.bin").map(String::as_str), Some("aaa"));
        assert_eq!(hits.get("/vol/b/two.bin").map(String::as_str), Some("bbb"));

        db.put_cached_media_signature(&MediaSignatureRow {
            path: "/vol/v/clip.mp4".into(),
            mtime_ns: 123_456,
            size: 5000,
            kind: "video".into(),
            hash_type: "dct3d_cut1".into(),
            hash_bits: 64,
            signature_blob: vec![1, 2, 3],
            width: Some(1920),
            height: Some(1080),
            duration_ms: Some(42_500),
            codec: Some("h264".into()),
            bitrate: Some(4000),
            exif_fields: 1,
            exif_timestamp: None,
            corrupt: false,
            corrupt_reason: None,
        })
        .unwrap();

        assert_eq!(
            db.get_cached_video_duration_ms("/vol/v/clip.mp4", 123_456, 5000)
                .unwrap(),
            Some(42_500)
        );

        let cleared = db
            .invalidate_path_prefixes(&["/vol/a".into(), "/vol/v/clip.mp4".into()])
            .unwrap();
        assert_eq!(cleared, 2);
        assert!(
            db.get_cached_hash("/vol/a/one.bin", 100, 10, 1, "blake3")
                .unwrap()
                .is_none()
        );
        assert!(
            db.get_cached_hash("/vol/b/two.bin", 200, 20, 2, "blake3")
                .unwrap()
                .is_some()
        );
        assert_eq!(
            db.get_cached_video_duration_ms("/vol/v/clip.mp4", 123_456, 5000)
                .unwrap(),
            None
        );
    }
}
