use std::sync::Mutex;
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

#[cfg(target_os = "linux")]
const SAMPLE_INTERVAL: Duration = Duration::from_millis(200);
#[cfg(target_os = "linux")]
const SMBD_CHECK_INTERVAL: Duration = Duration::from_secs(2);
#[cfg(any(target_os = "linux", test))]
const MAX_PACE_MS: u64 = 50;

#[derive(Debug, Default)]
struct GovernorState {
    #[cfg(target_os = "linux")]
    prev_cpu: Option<(u64, u64)>,
    #[cfg(target_os = "linux")]
    last_sample_at: Option<Instant>,
    #[cfg(target_os = "linux")]
    last_delay: Duration,
    #[cfg(target_os = "linux")]
    last_smbd_check: Option<Instant>,
    #[cfg(target_os = "linux")]
    smbd_active: bool,
}

#[derive(Debug, Default)]
pub struct LoadGovernor {
    state: Mutex<GovernorState>,
}

impl LoadGovernor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply_worker_priority() {
        #[cfg(unix)]
        {
            // SAFETY: setting nice=10 on the current process/thread via `setpriority` has no memory-safety preconditions.
            unsafe {
                let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            }
        }

        #[cfg(target_os = "linux")]
        {
            const IOPRIO_WHO_PROCESS: libc::c_int = 1;
            const IOPRIO_CLASS_BE: libc::c_int = 2;
            const IOPRIO_CLASS_IDLE: libc::c_int = 3;
            const IOPRIO_CLASS_SHIFT: libc::c_int = 13;

            let idle_prio = IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT;
            // SAFETY: `SYS_ioprio_set` takes `(which, who, ioprio)` for the calling Linux thread.
            let rc =
                unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, idle_prio) };
            if rc != 0 {
                let be_low_prio = (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | 7;
                // SAFETY: fallback to lowest best-effort priority if idle class requires elevated privileges.
                unsafe {
                    let _ = libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, be_low_prio);
                }
            }
        }
    }

    pub fn pace(&self) {
        let delay = self.current_delay();
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }

    #[cfg(target_os = "linux")]
    fn current_delay(&self) -> Duration {
        let now = Instant::now();
        let (should_sample, should_check_smbd, prev_smbd) = {
            let guard = self.state.lock().expect("governor lock poisoned");
            let sample = guard
                .last_sample_at
                .is_none_or(|t| now.saturating_duration_since(t) >= SAMPLE_INTERVAL);
            if !sample {
                return guard.last_delay;
            }
            let check_smbd = guard
                .last_smbd_check
                .is_none_or(|t| now.saturating_duration_since(t) >= SMBD_CHECK_INTERVAL);
            (true, check_smbd, guard.smbd_active)
        };

        if !should_sample {
            return Duration::ZERO;
        }

        let cpu_sample = std::fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|s| parse_proc_stat_cpu(&s));
        let smbd_active = if should_check_smbd {
            detect_active_nas_io_daemons()
        } else {
            prev_smbd
        };

        let mut guard = self.state.lock().expect("governor lock poisoned");
        guard.last_sample_at = Some(now);
        if should_check_smbd {
            guard.last_smbd_check = Some(now);
            guard.smbd_active = smbd_active;
        }

        if let Some(curr) = cpu_sample {
            if let Some(prev) = guard.prev_cpu
                && let Some(pct) = compute_iowait_pct(prev, curr)
            {
                guard.last_delay = compute_pace_delay(pct, smbd_active);
            } else {
                guard.last_delay = Duration::ZERO;
            }
            guard.prev_cpu = Some(curr);
        } else {
            guard.last_delay = Duration::ZERO;
        }

        guard.last_delay
    }

    #[cfg(not(target_os = "linux"))]
    fn current_delay(&self) -> Duration {
        let _ = &self.state;
        Duration::ZERO
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_stat_cpu(contents: &str) -> Option<(u64, u64)> {
    for line in contents.lines() {
        let Some(rest) = line.strip_prefix("cpu") else {
            continue;
        };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let mut total = 0u64;
        let mut iowait = 0u64;
        let mut count = 0usize;
        for tok in rest.split_ascii_whitespace().take(8) {
            let val = tok.parse::<u64>().ok()?;
            total = total.saturating_add(val);
            if count == 4 {
                iowait = val;
            }
            count += 1;
        }
        if count >= 5 {
            return Some((total, iowait));
        }
        return None;
    }
    None
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn compute_iowait_pct(prev: (u64, u64), curr: (u64, u64)) -> Option<f64> {
    let delta_total = curr.0.saturating_sub(prev.0);
    if delta_total == 0 {
        return None;
    }
    let delta_iowait = curr.1.saturating_sub(prev.1);
    Some(((delta_iowait as f64 / delta_total as f64) * 100.0).clamp(0.0, 100.0))
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn compute_pace_delay(iowait_pct: f64, smbd_active: bool) -> Duration {
    if iowait_pct <= 25.0 {
        if smbd_active && iowait_pct > 15.0 {
            return Duration::from_millis(5);
        }
        return Duration::ZERO;
    }
    let frac = ((iowait_pct - 25.0) / 50.0).clamp(0.0, 1.0);
    let mut ms = (frac * MAX_PACE_MS as f64).round() as u64;
    if smbd_active {
        ms = (ms.max(5) + 10).min(MAX_PACE_MS);
    }
    Duration::from_millis(ms.min(MAX_PACE_MS))
}

#[cfg(target_os = "linux")]
fn detect_active_nas_io_daemons() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let pid_dir = entry.path();
        let Ok(comm) = std::fs::read_to_string(pid_dir.join("comm")) else {
            continue;
        };
        let comm = comm.trim();
        let is_nas_daemon = comm == "smbd"
            || comm.starts_with("synofoto")
            || comm.starts_with("synoindex")
            || comm == "synomediaparserd";
        if !is_nas_daemon {
            continue;
        }
        if let Ok(stat) = std::fs::read_to_string(pid_dir.join("stat"))
            && let Some(rparen) = stat.rfind(')')
        {
            let state_ch = stat[rparen + 1..].trim_start().chars().next();
            if matches!(state_ch, Some('R' | 'D')) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_cpu_and_computes_iowait_delta() {
        let s1 = "cpu  1000 10 200 8000 500 20 30 0 100 0\ncpu0 500 5 100 4000 250 10 15 0\n";
        let s2 = "cpu  1100 10 250 8150 900 20 30 0 120 0\n";
        let c1 = parse_proc_stat_cpu(s1).unwrap();
        let c2 = parse_proc_stat_cpu(s2).unwrap();
        assert_eq!(c1, (9760, 500));
        assert_eq!(c2, (10460, 900));
        // delta_total = 700, delta_iowait = 400 => 57.1428...%
        let pct = compute_iowait_pct(c1, c2).unwrap();
        assert!((pct - (400.0 / 700.0) * 100.0).abs() < 0.01);
        assert!(compute_iowait_pct(c1, c1).is_none());
    }

    #[test]
    fn pace_delay_scales_above_25_percent_and_caps_at_50ms() {
        assert_eq!(compute_pace_delay(0.0, false), Duration::ZERO);
        assert_eq!(compute_pace_delay(25.0, false), Duration::ZERO);
        assert_eq!(compute_pace_delay(50.0, false), Duration::from_millis(25));
        assert_eq!(compute_pace_delay(75.0, false), Duration::from_millis(50));
        assert_eq!(compute_pace_delay(99.0, true), Duration::from_millis(50));
        assert_eq!(compute_pace_delay(20.0, true), Duration::from_millis(5));
        assert_eq!(compute_pace_delay(10.0, true), Duration::ZERO);
    }

    #[test]
    fn apply_worker_priority_and_pace_run_without_panicking() {
        LoadGovernor::apply_worker_priority();
        let gov = LoadGovernor::new();
        gov.pace();
    }
}
