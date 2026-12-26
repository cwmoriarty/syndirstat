use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::{
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as NotifyWatcher,
};
use syndirstat_core::db::Database;
use syndirstat_core::volumes::lexical_clean;
use tokio::sync::mpsc;

pub struct FsWatcher {
    inner: Mutex<WatcherState>,
    aliases: Arc<Mutex<Vec<(PathBuf, PathBuf)>>>,
}

struct WatcherState {
    watcher: Option<RecommendedWatcher>,
    watched_roots: HashSet<PathBuf>,
}

fn resolve_canonical_for_invalidation(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Some(canon);
    }
    let parent = path.parent()?;
    let file_name = path.file_name()?;
    let canon_parent = std::fs::canonicalize(parent).ok()?;
    Some(canon_parent.join(file_name))
}

fn collect_event_candidates(
    path: &Path,
    aliases: &[(PathBuf, PathBuf)],
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    let mut push_unique = |p: &Path| {
        let s = p.to_string_lossy().into_owned();
        if seen.insert(s.clone()) {
            out.push(s);
        }
    };
    let lexical = lexical_clean(path);
    push_unique(&lexical);
    if let Some(canon) = resolve_canonical_for_invalidation(path) {
        if canon != lexical {
            push_unique(&canon);
        }
        for (canon_root, lex_root) in aliases {
            if let Ok(rel) = canon.strip_prefix(canon_root) {
                let mapped = if rel.as_os_str().is_empty() {
                    lex_root.clone()
                } else {
                    lex_root.join(rel)
                };
                push_unique(&mapped);
            }
        }
    }
    for (canon_root, lex_root) in aliases {
        if let Ok(rel) = lexical.strip_prefix(lex_root) {
            let mapped = if rel.as_os_str().is_empty() {
                canon_root.clone()
            } else {
                canon_root.join(rel)
            };
            push_unique(&mapped);
        }
    }
}

fn invalidate_event_paths_batch(db: &Database, paths: &[PathBuf], aliases: &[(PathBuf, PathBuf)]) {
    let mut candidates = Vec::with_capacity(paths.len() * 2);
    let mut seen = HashSet::with_capacity(paths.len() * 2);
    for path in paths {
        collect_event_candidates(path, aliases, &mut candidates, &mut seen);
    }
    if !candidates.is_empty() {
        let _ = db.invalidate_path_prefixes(&candidates);
    }
}

#[cfg(test)]
fn invalidate_event_paths(db: &Database, path: &Path, aliases: &[(PathBuf, PathBuf)]) {
    invalidate_event_paths_batch(db, &[path.to_path_buf()], aliases);
}

impl FsWatcher {
    pub fn start(db: Arc<Database>) -> Arc<Self> {
        const WATCHER_CHANNEL_CAP: usize = 4096;
        const WATCHER_BATCH_MAX: usize = 128;
        let (tx, mut rx) = mpsc::channel::<PathBuf>(WATCHER_CHANNEL_CAP);
        let aliases = Arc::new(Mutex::new(Vec::<(PathBuf, PathBuf)>::new()));
        let aliases_for_task = Arc::clone(&aliases);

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
                        let _ = tx.try_send(path);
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
            let mut batch: Vec<PathBuf> = Vec::with_capacity(WATCHER_BATCH_MAX);
            while let Some(first_path) = rx.recv().await {
                batch.clear();
                let now = Instant::now();
                let push_if_fresh =
                    |p: PathBuf, recent: &mut HashMap<PathBuf, Instant>, out: &mut Vec<PathBuf>| {
                        if recent.get(&p).is_some_and(|prev| {
                            now.duration_since(*prev) < Duration::from_millis(200)
                        }) {
                            return;
                        }
                        recent.insert(p.clone(), now);
                        out.push(p);
                    };

                push_if_fresh(first_path, &mut recent, &mut batch);
                // Drain burst events into a single SQLite transaction instead of one commit per event.
                while batch.len() < WATCHER_BATCH_MAX {
                    match rx.try_recv() {
                        Ok(next_path) => push_if_fresh(next_path, &mut recent, &mut batch),
                        Err(_) => break,
                    }
                }
                if recent.len() > 2048 {
                    recent.retain(|_, ts| now.duration_since(*ts) < Duration::from_secs(5));
                }
                if batch.is_empty() {
                    continue;
                }

                let db_ref = Arc::clone(&db);
                let aliases_ref = Arc::clone(&aliases_for_task);
                let paths_to_invalidate = std::mem::take(&mut batch);
                let _ = tokio::task::spawn_blocking(move || {
                    let alias_snapshot = aliases_ref
                        .lock()
                        .expect("watcher aliases mutex poisoned")
                        .clone();
                    invalidate_event_paths_batch(&db_ref, &paths_to_invalidate, &alias_snapshot);
                })
                .await;
            }
        });

        Arc::new(Self {
            inner: Mutex::new(WatcherState {
                watcher,
                watched_roots: HashSet::new(),
            }),
            aliases,
        })
    }

    /// Registers `path` with the OS watcher. Gracefully logs and continues if OS watch limits
    /// (`ENOSPC` / `max_user_watches`) or permissions prevent watching.
    pub fn watch_path(&self, path: &Path) {
        let lexical = lexical_clean(path);
        let canonical = path.canonicalize().unwrap_or_else(|_| lexical.clone());
        if canonical != lexical {
            let mut alias_guard = self.aliases.lock().expect("watcher aliases mutex poisoned");
            let pair = (canonical.clone(), lexical);
            if !alias_guard.contains(&pair) {
                alias_guard.push(pair);
            }
        }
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

    #[cfg(unix)]
    #[test]
    fn invalidate_event_paths_clears_both_lexical_and_canonical_symlink_entries() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        let real_root = dir.path().join("real_root");
        let link_root = dir.path().join("link_root");
        fs::create_dir_all(&db_dir).unwrap();
        fs::create_dir_all(&real_root).unwrap();
        std::os::unix::fs::symlink(&real_root, &link_root).unwrap();

        let db = Database::new_unchecked_for_test(&db_dir).unwrap();
        let real_file = real_root.join("photo.jpg");
        let link_file = link_root.join("photo.jpg");
        fs::write(&real_file, b"abc").unwrap();

        let canon_file = real_file.canonicalize().unwrap();
        let canon_str = canon_file.to_string_lossy().into_owned();
        let link_str = link_file.to_string_lossy().into_owned();
        db.put_cached_hashes(&[
            CachedHashRow {
                path: canon_str.clone(),
                size: 3,
                mtime_sec: 100,
                mtime_nsec: 0,
                algo: "blake3".into(),
                digest: "1111".into(),
            },
            CachedHashRow {
                path: link_str.clone(),
                size: 3,
                mtime_sec: 100,
                mtime_nsec: 0,
                algo: "blake3".into(),
                digest: "2222".into(),
            },
        ])
        .unwrap();

        let canon_root = real_root.canonicalize().unwrap();
        invalidate_event_paths(&db, &link_file, &[(canon_root, link_root.clone())]);

        assert!(
            db.get_cached_hash(&canon_str, 3, 100, 0, "blake3")
                .unwrap()
                .is_none()
        );
        assert!(
            db.get_cached_hash(&link_str, 3, 100, 0, "blake3")
                .unwrap()
                .is_none()
        );
    }
}
