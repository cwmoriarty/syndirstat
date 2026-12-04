use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::{
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as NotifyWatcher,
};
use syndirstat_core::db::Database;
use tokio::sync::mpsc;

pub struct FsWatcher {
    inner: Mutex<WatcherState>,
}

struct WatcherState {
    watcher: Option<RecommendedWatcher>,
    watched_roots: HashSet<PathBuf>,
}

impl FsWatcher {
    pub fn start(db: Arc<Database>) -> Arc<Self> {
        let (tx, mut rx) = mpsc::unbounded_channel::<PathBuf>();

        let watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                let Ok(event) = res else {
                    return;
                };
                if matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                ) {
                    for path in event.paths {
                        let _ = tx.send(path);
                    }
                }
            },
            Config::default(),
        );

        let watcher = match watcher {
            Ok(w) => Some(w),
            Err(err) => {
                eprintln!("[Watcher] Filesystem watcher disabled: {err}");
                None
            }
        };

        tokio::spawn(async move {
            let mut recent: HashMap<PathBuf, Instant> = HashMap::new();
            while let Some(path) = rx.recv().await {
                let now = Instant::now();
                if recent
                    .get(&path)
                    .is_some_and(|prev| now.duration_since(*prev) < Duration::from_millis(200))
                {
                    continue;
                }
                recent.insert(path.clone(), now);
                if recent.len() > 2048 {
                    recent.retain(|_, ts| now.duration_since(*ts) < Duration::from_secs(5));
                }

                let db_ref = Arc::clone(&db);
                let path_str = path.to_string_lossy().into_owned();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = db_ref.invalidate_path_prefix(&path_str);
                })
                .await;
            }
        });

        Arc::new(Self {
            inner: Mutex::new(WatcherState {
                watcher,
                watched_roots: HashSet::new(),
            }),
        })
    }

    /// Registers `path` with the OS watcher. Gracefully logs and continues if OS watch limits
    /// (`ENOSPC` / `max_user_watches`) or permissions prevent watching.
    pub fn watch_path(&self, path: &Path) {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let mut guard = self.inner.lock().expect("watcher mutex poisoned");
        if guard.watched_roots.contains(&canonical) {
            return;
        }
        // Avoid adding redundant nested watches when an ancestor directory is already watched.
        if guard
            .watched_roots
            .iter()
            .any(|existing| canonical.starts_with(existing))
        {
            return;
        }
        let Some(ref mut w) = guard.watcher else {
            return;
        };
        match w.watch(&canonical, RecursiveMode::Recursive) {
            Ok(()) => {
                guard.watched_roots.insert(canonical);
            }
            Err(err) => {
                eprintln!(
                    "[Watcher] Warning: unable to watch {} ({err}); continuing without live watch for this path",
                    canonical.display()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use syndirstat_core::models::CachedHashRow;
    use tempfile::TempDir;

    #[tokio::test]
    async fn watcher_gracefully_ignores_missing_path_and_invalidates_modified_files() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        let watch_dir = dir.path().join("watched");
        fs::create_dir_all(&db_dir).unwrap();
        fs::create_dir_all(&watch_dir).unwrap();

        let db = Arc::new(Database::new_unchecked_for_test(&db_dir).unwrap());
        let watcher = FsWatcher::start(Arc::clone(&db));

        // Non-existent path must degrade gracefully without panicking.
        watcher.watch_path(&dir.path().join("does_not_exist"));

        let file_path = watch_dir.join("sample.bin");
        fs::write(&file_path, b"hello").unwrap();
        let canonical_file = file_path
            .canonicalize()
            .unwrap_or_else(|_| file_path.clone());
        let canonical_str = canonical_file.to_string_lossy().into_owned();

        db.put_cached_hashes(&[CachedHashRow {
            path: canonical_str.clone(),
            size: 5,
            mtime_sec: 100,
            mtime_nsec: 0,
            algo: "blake3".into(),
            digest: "deadbeef".into(),
        }])
        .unwrap();
        assert!(
            db.get_cached_hash(&canonical_str, 5, 100, 0, "blake3")
                .unwrap()
                .is_some()
        );

        watcher.watch_path(&watch_dir);
        tokio::time::sleep(Duration::from_millis(100)).await;
        fs::write(&file_path, b"updated content").unwrap();

        let mut invalidated = false;
        for _ in 0..40 {
            if db
                .get_cached_hash(&canonical_str, 5, 100, 0, "blake3")
                .unwrap()
                .is_none()
            {
                invalidated = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            invalidated,
            "cached hash should be invalidated on file modification"
        );
    }
}
