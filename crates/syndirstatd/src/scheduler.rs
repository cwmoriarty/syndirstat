use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Datelike, Days, Local, NaiveDate, NaiveTime, TimeZone, Timelike};
use syndirstat_core::db::Database;
use syndirstat_core::models::ScanSchedule;
use syndirstat_core::scanner::Scanner;
use tokio::sync::watch;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduledRunOutcome {
    pub dedupe_groups: Option<u64>,
    pub dedupe_reclaimable_bytes: Option<u64>,
    pub dedupe_at: Option<String>,
    pub dedupe_note: String,
}

pub type RunScanFuture = Pin<Box<dyn Future<Output = Result<ScheduledRunOutcome, String>> + Send>>;
pub type RunScanFn = Arc<dyn Fn(ScanSchedule) -> RunScanFuture + Send + Sync>;

pub struct Scheduler {
    db: Arc<Database>,
    scanner: Arc<Scanner>,
    run_scan: RunScanFn,
    running: Arc<AtomicBool>,
    check_interval: Duration,
}

impl Scheduler {
    pub fn new(db: Arc<Database>, scanner: Arc<Scanner>, run_scan: RunScanFn) -> Arc<Self> {
        Arc::new(Self {
            db,
            scanner,
            run_scan,
            running: Arc::new(AtomicBool::new(false)),
            check_interval: Duration::from_secs(30),
        })
    }

    pub fn start(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let sched = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(sched.check_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate first tick at t=0, matching Go time.NewTicker behavior.
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        sched.tick(Local::now()).await;
                    }
                }
            }
        });
    }

    pub async fn tick(&self, now: DateTime<Local>) {
        if self.scanner.is_active() || self.running.load(Ordering::Acquire) {
            return;
        }

        let db = Arc::clone(&self.db);
        let schedules = match tokio::task::spawn_blocking(move || db.list_schedules()).await {
            Ok(Ok(list)) => list,
            Ok(Err(e)) => {
                eprintln!("[Scheduler] Failed listing schedules: {e}");
                return;
            }
            Err(e) => {
                eprintln!("[Scheduler] Task join error: {e}");
                return;
            }
        };

        for mut sched in schedules {
            if !sched.enabled {
                continue;
            }
            let next_run = sched
                .next_run_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Local));

            let Some(next_dt) = next_run else {
                sched.next_run_at = Some(compute_next_run(&sched, now).to_rfc3339());
                let db = Arc::clone(&self.db);
                let _ = tokio::task::spawn_blocking(move || db.save_schedule(&mut sched)).await;
                continue;
            };

            if now >= next_dt {
                self.execute_schedule(sched).await;
                return;
            }
        }
    }

    pub async fn trigger_now(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let db = Arc::clone(&self.db);
        let id_owned = id.to_string();
        let sched = tokio::task::spawn_blocking(move || db.get_schedule(&id_owned))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;

        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.execute_schedule(sched).await;
        });
        Ok(())
    }

    async fn execute_schedule(&self, mut sched: ScanSchedule) {
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        struct ResetRunning(Arc<AtomicBool>);
        impl Drop for ResetRunning {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = ResetRunning(Arc::clone(&self.running));

        let started = Local::now();
        sched.last_status = "running".to_string();
        sched.last_error.clear();
        {
            let db = Arc::clone(&self.db);
            let mut running_sched = sched.clone();
            let _ = tokio::task::spawn_blocking(move || db.save_schedule(&mut running_sched)).await;
        }

        let scan_res = (self.run_scan)(sched.clone()).await;
        let finished = Local::now();

        let db = Arc::clone(&self.db);
        let sched_id = sched.id.clone();
        let path_for_log = sched.path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(mut current) = db.get_schedule(&sched_id) else {
                return;
            };
            current.last_run_at = Some(finished.to_rfc3339());
            current.next_run_at = if current.enabled {
                Some(compute_next_run(&current, finished).to_rfc3339())
            } else {
                None
            };
            match scan_res {
                Ok(outcome) => {
                    current.last_status = "ok".to_string();
                    current.last_error.clear();
                    if outcome.dedupe_groups.is_some() {
                        current.last_dedupe_groups = outcome.dedupe_groups;
                    }
                    if outcome.dedupe_reclaimable_bytes.is_some() {
                        current.last_dedupe_reclaimable_bytes = outcome.dedupe_reclaimable_bytes;
                    }
                    if outcome.dedupe_at.is_some() {
                        current.last_dedupe_at = outcome.dedupe_at;
                    }
                    current.last_dedupe_note = outcome.dedupe_note;
                    eprintln!(
                        "[Scheduler] Scheduled scan for {} completed (started {})",
                        path_for_log,
                        started.to_rfc3339()
                    );
                }
                Err(err) => {
                    current.last_status = "error".to_string();
                    current.last_error = err.clone();
                    eprintln!("[Scheduler] Scheduled scan for {path_for_log} failed: {err}");
                }
            }
            let _ = db.save_schedule(&mut current);
        })
        .await;
    }
}

pub fn compute_next_run(s: &ScanSchedule, from: DateTime<Local>) -> DateTime<Local> {
    let hour = s.hour.clamp(0, 23) as u32;
    let minute = s.minute.clamp(0, 59) as u32;
    let target_weekday = s.weekday.clamp(0, 6) as u32;

    match s.frequency.as_str() {
        "hourly" => {
            let mut cand = resolve_local_datetime(from.date_naive(), from.hour(), minute, from);
            if cand <= from {
                cand += chrono::TimeDelta::hours(1);
            }
            cand
        }
        "weekly" => {
            let from_wd = from.weekday().num_days_from_sunday();
            let days_ahead = (target_weekday + 7 - from_wd) % 7;
            let target_date = from
                .date_naive()
                .checked_add_days(Days::new(u64::from(days_ahead)))
                .unwrap_or_else(|| from.date_naive());
            let mut cand = resolve_local_datetime(target_date, hour, minute, from);
            if cand <= from {
                let next_date = target_date
                    .checked_add_days(Days::new(7))
                    .unwrap_or(target_date);
                cand = resolve_local_datetime(next_date, hour, minute, from);
            }
            cand
        }
        _ => {
            let mut cand = resolve_local_datetime(from.date_naive(), hour, minute, from);
            if cand <= from {
                let next_date = from
                    .date_naive()
                    .checked_add_days(Days::new(1))
                    .unwrap_or_else(|| from.date_naive());
                cand = resolve_local_datetime(next_date, hour, minute, from);
            }
            cand
        }
    }
}

fn resolve_local_datetime(
    date: NaiveDate,
    hour: u32,
    minute: u32,
    fallback: DateTime<Local>,
) -> DateTime<Local> {
    let Some(time) = NaiveTime::from_hms_opt(hour, minute, 0) else {
        return fallback + chrono::TimeDelta::hours(1);
    };
    let naive = date.and_time(time);
    Local
        .from_local_datetime(&naive)
        .earliest()
        .unwrap_or_else(|| fallback + chrono::TimeDelta::hours(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_next_run_handles_hourly_daily_and_weekly() {
        let base_date = NaiveDate::from_ymd_opt(2026, 6, 10).unwrap(); // Wednesday (num_days_from_sunday = 3)
        let from = resolve_local_datetime(base_date, 10, 30, Local::now());

        let hourly_before = ScanSchedule {
            frequency: "hourly".into(),
            minute: 45,
            ..Default::default()
        };
        let next_h1 = compute_next_run(&hourly_before, from);
        assert_eq!(next_h1.hour(), 10);
        assert_eq!(next_h1.minute(), 45);

        let hourly_after = ScanSchedule {
            frequency: "hourly".into(),
            minute: 15,
            ..Default::default()
        };
        let next_h2 = compute_next_run(&hourly_after, from);
        assert_eq!(next_h2.hour(), 11);
        assert_eq!(next_h2.minute(), 15);

        let daily_past = ScanSchedule {
            frequency: "daily".into(),
            hour: 3,
            minute: 0,
            ..Default::default()
        };
        let next_d = compute_next_run(&daily_past, from);
        assert_eq!(
            next_d.date_naive(),
            NaiveDate::from_ymd_opt(2026, 6, 11).unwrap()
        );
        assert_eq!(next_d.hour(), 3);

        let weekly_same_day_past = ScanSchedule {
            frequency: "weekly".into(),
            weekday: 3, // Wednesday
            hour: 9,
            minute: 0,
            ..Default::default()
        };
        let next_w = compute_next_run(&weekly_same_day_past, from);
        assert_eq!(
            next_w.date_naive(),
            NaiveDate::from_ymd_opt(2026, 6, 17).unwrap()
        );
    }
}
