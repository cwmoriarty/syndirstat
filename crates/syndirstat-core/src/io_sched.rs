use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use rayon::prelude::*;

use crate::governor::LoadGovernor;
use crate::platform::{PlatformOps, PoolId, PoolInfo};

pub const READ_BUFFER_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("operation cancelled")
    }
}

impl std::error::Error for Cancelled {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledFile {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolMode {
    RotationalLba,
    ParallelSsd,
    Mixed,
}

impl PoolMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RotationalLba => "rotational_lba",
            Self::ParallelSsd => "parallel_ssd",
            Self::Mixed => "mixed",
        }
    }
}

pub struct IoScheduler<'a> {
    platform: &'a dyn PlatformOps,
    governor: LoadGovernor,
    cancel: &'a AtomicBool,
    dev_pool_cache: Mutex<HashMap<u64, PoolInfo>>,
    rayon_pool: OnceLock<Option<rayon::ThreadPool>>,
}

impl<'a> IoScheduler<'a> {
    pub fn new(platform: &'a dyn PlatformOps, cancel: &'a AtomicBool) -> Self {
        Self {
            platform,
            governor: LoadGovernor::new(),
            cancel,
            dev_pool_cache: Mutex::new(HashMap::new()),
            rayon_pool: OnceLock::new(),
        }
    }

    pub fn pool_info(&self, dev: u64, path: &Path) -> PoolInfo {
        if dev != 0
            && let Some(cached) = self
                .dev_pool_cache
                .lock()
                .expect("pool cache lock poisoned")
                .get(&dev)
                .cloned()
        {
            return cached;
        }
        let info = self.platform.pool_for_dev(dev, path);
        if dev != 0 {
            self.dev_pool_cache
                .lock()
                .expect("pool cache lock poisoned")
                .insert(dev, info.clone());
        }
        info
    }

    pub fn classify_pool_mode(&self, items: &[ScheduledFile]) -> PoolMode {
        let mut has_rotational = false;
        let mut has_non_rotational = false;
        let mut seen_pools = HashMap::<PoolId, bool>::new();

        for item in items {
            let info = self.pool_info(item.dev, &item.path);
            seen_pools.entry(info.id).or_insert(info.is_rotational);
        }

        for is_rot in seen_pools.into_values() {
            if is_rot {
                has_rotational = true;
            } else {
                has_non_rotational = true;
            }
        }

        match (has_rotational, has_non_rotational) {
            (true, true) => PoolMode::Mixed,
            (true, false) => PoolMode::RotationalLba,
            (false, _) => PoolMode::ParallelSsd,
        }
    }

    fn get_rayon_pool(&self) -> Option<&rayon::ThreadPool> {
        self.rayon_pool
            .get_or_init(|| {
                let threads = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
                    .clamp(4, 8);
                rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .thread_name(|idx| format!("syndirstat-ssd-{idx}"))
                    .start_handler(|_| LoadGovernor::apply_worker_priority())
                    .build()
                    .ok()
            })
            .as_ref()
    }

    pub fn execute_reads<T, F>(&self, items: Vec<ScheduledFile>, op: F) -> Result<Vec<T>, Cancelled>
    where
        T: Send,
        F: Fn(&ScheduledFile, &mut [u8]) -> T + Send + Sync,
    {
        if self.cancel.load(Ordering::Acquire) {
            return Err(Cancelled);
        }
        if items.is_empty() {
            return Ok(Vec::new());
        }

        let mut pools: BTreeMap<PoolId, (bool, Vec<ScheduledFile>)> = BTreeMap::new();
        for item in items {
            let info = self.pool_info(item.dev, &item.path);
            let entry = pools
                .entry(info.id)
                .or_insert_with(|| (info.is_rotational, Vec::new()));
            entry.1.push(item);
        }

        let mut rotational_pools = Vec::new();
        let mut ssd_items = Vec::new();
        for (_pool_id, (is_rotational, pool_items)) in pools {
            if is_rotational {
                rotational_pools.push(pool_items);
            } else {
                ssd_items.extend(pool_items);
            }
        }

        let total_len = rotational_pools.iter().map(Vec::len).sum::<usize>() + ssd_items.len();
        let mut all_results = Vec::with_capacity(total_len);
        let op_ref = &op;

        if rotational_pools.is_empty() {
            let mut ssd_out = self.run_ssd_items(ssd_items, op_ref)?;
            all_results.append(&mut ssd_out);
            return Ok(all_results);
        }

        let mut rot_outcomes: Vec<Result<Vec<T>, Cancelled>> = Vec::new();
        let mut ssd_outcome: Result<Vec<T>, Cancelled> = Ok(Vec::new());

        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(rotational_pools.len());
            for pool_items in rotational_pools {
                handles.push(scope.spawn(move || self.run_rotational_pool(pool_items, op_ref)));
            }

            if !ssd_items.is_empty() {
                ssd_outcome = self.run_ssd_items(ssd_items, op_ref);
            }

            for handle in handles {
                let res = handle.join().unwrap_or_else(|_| Err(Cancelled));
                rot_outcomes.push(res);
            }
        });

        for outcome in rot_outcomes {
            all_results.append(&mut outcome?);
        }
        all_results.append(&mut ssd_outcome?);

        if self.cancel.load(Ordering::Acquire) {
            return Err(Cancelled);
        }
        Ok(all_results)
    }

    fn run_rotational_pool<T, F>(
        &self,
        mut pool_items: Vec<ScheduledFile>,
        op: &F,
    ) -> Result<Vec<T>, Cancelled>
    where
        F: Fn(&ScheduledFile, &mut [u8]) -> T,
    {
        LoadGovernor::apply_worker_priority();

        // Pre-sort by inode/path before querying extents so inode metadata lookups are sequential on HDD.
        pool_items.sort_by(|a, b| a.ino.cmp(&b.ino).then_with(|| a.path.cmp(&b.path)));

        let mut with_lba = Vec::with_capacity(pool_items.len());
        for item in pool_items {
            if self.cancel.load(Ordering::Acquire) {
                return Err(Cancelled);
            }
            let first_lba = self.platform.first_lba(&item.path, item.size).unwrap_or(0);
            with_lba.push((first_lba, item));
        }

        with_lba.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.ino.cmp(&b.1.ino))
                .then_with(|| a.1.path.cmp(&b.1.path))
        });

        let mut buf = vec![0u8; READ_BUFFER_BYTES];
        let mut out = Vec::with_capacity(with_lba.len());
        for (_lba, item) in with_lba {
            if self.cancel.load(Ordering::Acquire) {
                return Err(Cancelled);
            }
            self.governor.pace();
            if self.cancel.load(Ordering::Acquire) {
                return Err(Cancelled);
            }
            out.push(op(&item, &mut buf));
        }

        Ok(out)
    }

    fn run_ssd_items<T, F>(
        &self,
        mut ssd_items: Vec<ScheduledFile>,
        op: &F,
    ) -> Result<Vec<T>, Cancelled>
    where
        T: Send,
        F: Fn(&ScheduledFile, &mut [u8]) -> T + Send + Sync,
    {
        if ssd_items.is_empty() {
            return Ok(Vec::new());
        }

        ssd_items.sort_by(|a, b| a.ino.cmp(&b.ino).then_with(|| a.path.cmp(&b.path)));

        if let Some(pool) = self.get_rayon_pool() {
            let cancelled = AtomicBool::new(false);
            let mapped: Vec<Option<T>> = pool.install(|| {
                ssd_items
                    .into_par_iter()
                    .map_init(
                        || vec![0u8; READ_BUFFER_BYTES],
                        |buf, item| {
                            if self.cancel.load(Ordering::Acquire) {
                                cancelled.store(true, Ordering::Release);
                                return None;
                            }
                            self.governor.pace();
                            if self.cancel.load(Ordering::Acquire) {
                                cancelled.store(true, Ordering::Release);
                                return None;
                            }
                            Some(op(&item, buf))
                        },
                    )
                    .collect()
            });

            if cancelled.load(Ordering::Acquire) || self.cancel.load(Ordering::Acquire) {
                return Err(Cancelled);
            }
            let mut out = Vec::with_capacity(mapped.len());
            for val in mapped {
                let Some(v) = val else {
                    return Err(Cancelled);
                };
                out.push(v);
            }
            Ok(out)
        } else {
            let mut buf = vec![0u8; READ_BUFFER_BYTES];
            let mut out = Vec::with_capacity(ssd_items.len());
            for item in ssd_items {
                if self.cancel.load(Ordering::Acquire) {
                    return Err(Cancelled);
                }
                self.governor.pace();
                if self.cancel.load(Ordering::Acquire) {
                    return Err(Cancelled);
                }
                out.push(op(&item, &mut buf));
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{ExtentSummary, MockPlatform};
    use std::collections::HashSet;
    use std::sync::Mutex;

    #[test]
    fn rotational_pool_runs_single_threaded_in_lba_then_ino_order() {
        let mock = MockPlatform::default()
            .with_rotational(10, true)
            .with_extent(
                "/volume1/fileA.bin",
                ExtentSummary {
                    first_lba: 500,
                    ..Default::default()
                },
            )
            .with_extent(
                "/volume1/fileB.bin",
                ExtentSummary {
                    first_lba: 250,
                    ..Default::default()
                },
            )
            .with_extent(
                "/volume1/fileC.bin",
                ExtentSummary {
                    first_lba: 100,
                    ..Default::default()
                },
            )
            .with_extent(
                "/volume1/fileD.bin",
                ExtentSummary {
                    first_lba: 250,
                    ..Default::default()
                },
            );

        let cancel = AtomicBool::new(false);
        let sched = IoScheduler::new(&mock, &cancel);
        let items = vec![
            ScheduledFile {
                path: PathBuf::from("/volume1/fileA.bin"),
                dev: 10,
                ino: 1,
                size: 1024,
            },
            ScheduledFile {
                path: PathBuf::from("/volume1/fileB.bin"),
                dev: 10,
                ino: 20,
                size: 1024,
            },
            ScheduledFile {
                path: PathBuf::from("/volume1/fileC.bin"),
                dev: 10,
                ino: 30,
                size: 1024,
            },
            ScheduledFile {
                path: PathBuf::from("/volume1/fileD.bin"),
                dev: 10,
                ino: 5,
                size: 1024,
            },
        ];

        assert_eq!(sched.classify_pool_mode(&items), PoolMode::RotationalLba);

        let seen = Mutex::new(Vec::new());
        let results = sched
            .execute_reads(items, |item, buf| {
                assert_eq!(buf.len(), READ_BUFFER_BYTES);
                seen.lock()
                    .unwrap()
                    .push((std::thread::current().id(), item.path.clone()));
                item.path.clone()
            })
            .unwrap();

        let recorded = seen.into_inner().unwrap();
        let threads: HashSet<_> = recorded.iter().map(|(tid, _)| *tid).collect();
        assert_eq!(threads.len(), 1);

        let order: Vec<_> = recorded.into_iter().map(|(_, p)| p).collect();
        assert_eq!(
            order,
            vec![
                PathBuf::from("/volume1/fileC.bin"),
                PathBuf::from("/volume1/fileD.bin"),
                PathBuf::from("/volume1/fileB.bin"),
                PathBuf::from("/volume1/fileA.bin"),
            ]
        );
        assert_eq!(results, order);
    }

    #[test]
    fn non_rotational_pool_runs_with_128k_buffer_and_respects_cancel() {
        let mock = MockPlatform::default().with_rotational(20, false);
        let cancel = AtomicBool::new(false);
        let sched = IoScheduler::new(&mock, &cancel);
        let items: Vec<_> = (0..16)
            .map(|i| ScheduledFile {
                path: PathBuf::from(format!("/nvme/f{i}.bin")),
                dev: 20,
                ino: 16 - i,
                size: 4096,
            })
            .collect();

        assert_eq!(sched.classify_pool_mode(&items), PoolMode::ParallelSsd);
        let res = sched
            .execute_reads(items.clone(), |item, buf| {
                assert_eq!(buf.len(), READ_BUFFER_BYTES);
                item.ino
            })
            .unwrap();
        assert_eq!(res.len(), 16);

        cancel.store(true, Ordering::Release);
        assert_eq!(sched.execute_reads(items, |_, _| 1usize), Err(Cancelled));
    }

    #[test]
    fn mixed_pools_serialize_shared_rotational_pool_across_subvolume_devs() {
        let rot_pool = PoolInfo {
            id: 900,
            mount_path: "/volume1".to_string(),
            fs_type: "btrfs".to_string(),
            is_rotational: true,
        };
        let ssd_pool = PoolInfo {
            id: 901,
            mount_path: "/volume2".to_string(),
            fs_type: "btrfs".to_string(),
            is_rotational: false,
        };
        let mock = MockPlatform::default()
            .with_pool(101, rot_pool.clone())
            .with_pool(102, rot_pool)
            .with_pool(201, ssd_pool)
            .with_extent(
                "/volume1/sub1/late.bin",
                ExtentSummary {
                    first_lba: 800,
                    ..Default::default()
                },
            )
            .with_extent(
                "/volume1/sub2/early.bin",
                ExtentSummary {
                    first_lba: 50,
                    ..Default::default()
                },
            );

        let cancel = AtomicBool::new(false);
        let sched = IoScheduler::new(&mock, &cancel);
        let items = vec![
            ScheduledFile {
                path: PathBuf::from("/volume1/sub1/late.bin"),
                dev: 101,
                ino: 1,
                size: 1024,
            },
            ScheduledFile {
                path: PathBuf::from("/volume1/sub2/early.bin"),
                dev: 102,
                ino: 2,
                size: 1024,
            },
            ScheduledFile {
                path: PathBuf::from("/volume2/nvme.bin"),
                dev: 201,
                ino: 3,
                size: 1024,
            },
        ];

        assert_eq!(sched.classify_pool_mode(&items), PoolMode::Mixed);

        let rot_calls = Mutex::new(Vec::new());
        let res = sched
            .execute_reads(items, |item, _| {
                if item.dev != 201 {
                    rot_calls
                        .lock()
                        .unwrap()
                        .push((std::thread::current().id(), item.path.clone()));
                }
                item.path.clone()
            })
            .unwrap();
        assert_eq!(res.len(), 3);

        let recorded = rot_calls.into_inner().unwrap();
        let rot_threads: HashSet<_> = recorded.iter().map(|(tid, _)| *tid).collect();
        assert_eq!(rot_threads.len(), 1);
        let rot_paths: Vec<_> = recorded.into_iter().map(|(_, p)| p).collect();
        assert_eq!(
            rot_paths,
            vec![
                PathBuf::from("/volume1/sub2/early.bin"),
                PathBuf::from("/volume1/sub1/late.bin"),
            ]
        );
    }
}
