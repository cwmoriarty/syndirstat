use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use syndirstat_core::dedupe::find_exact_duplicates;
use syndirstat_core::models::{
    DuplicateReport, ExactDedupeParams, HashAlgo, ScanOptions, ScanSnapshot,
};
use syndirstat_core::platform::RealPlatform;
use syndirstat_core::remediate::{
    KeepPolicy, RemediationAction, RemediationOp, RemediationOutcome, RemediationPlan,
    RemediationRequest, apply_keep_policy, execute_remediation, plan_remediation,
};
use syndirstat_core::scanner::Scanner;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliHashAlgo {
    Blake3,
    Xxh3,
    Sha256,
}

impl From<CliHashAlgo> for HashAlgo {
    fn from(value: CliHashAlgo) -> Self {
        match value {
            CliHashAlgo::Blake3 => HashAlgo::Blake3,
            CliHashAlgo::Xxh3 => HashAlgo::Xxh3,
            CliHashAlgo::Sha256 => HashAlgo::Sha256,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliRemediationAction {
    Recycle,
    Reflink,
    Hardlink,
}

impl From<CliRemediationAction> for RemediationAction {
    fn from(value: CliRemediationAction) -> Self {
        match value {
            CliRemediationAction::Recycle => RemediationAction::Recycle,
            CliRemediationAction::Reflink => RemediationAction::Reflink,
            CliRemediationAction::Hardlink => RemediationAction::Hardlink,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "syndirstat-tui",
    version,
    about = "SynDirStat CLI & diagnostic engine (dry-run by default)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Scan a directory and report size, file counts, and DSM bloat summary
    Scan {
        /// Directory path to scan
        path: PathBuf,
        /// Emit JSON output
        #[arg(long)]
        json: bool,
    },
    /// Detect exact file and folder duplicates (dry-run by default)
    Dedupe {
        /// Directory path to scan and deduplicate
        path: PathBuf,
        /// Minimum file size in bytes to consider
        #[arg(long, default_value_t = 65_536)]
        min_size: u64,
        /// Content hash algorithm
        #[arg(long, value_enum, default_value_t = CliHashAlgo::Blake3)]
        algo: CliHashAlgo,
        /// Optional remediation action (dry-run unless --execute is passed)
        #[arg(long, value_enum)]
        remediate: Option<CliRemediationAction>,
        /// Execute remediation changes on disk (default is dry-run)
        #[arg(long, default_value_t = false)]
        execute: bool,
        /// Emit JSON output
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Serialize)]
struct DedupeCliJson {
    dry_run: bool,
    report: DuplicateReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<RemediationPlan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<RemediationOutcome>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run_cli(cli) {
        Ok(output) => {
            println!("{output}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_cli(cli: Cli) -> Result<String, String> {
    match cli.command {
        Commands::Scan { path, json } => run_scan(path, json),
        Commands::Dedupe {
            path,
            min_size,
            algo,
            remediate,
            execute,
            json,
        } => run_dedupe(path, min_size, algo.into(), remediate, execute, json),
    }
}

fn run_scan(path: PathBuf, json: bool) -> Result<String, String> {
    let scanner = Scanner::new(Arc::new(RealPlatform));
    let snapshot = scanner
        .scan_path(&path, ScanOptions::default())
        .map_err(|e| e.to_string())?;

    if json {
        serde_json::to_string_pretty(&snapshot).map_err(|e| e.to_string())
    } else {
        Ok(format_scan_summary(&snapshot))
    }
}

fn run_dedupe(
    path: PathBuf,
    min_size: u64,
    hash_algo: HashAlgo,
    remediate: Option<CliRemediationAction>,
    execute: bool,
    json: bool,
) -> Result<String, String> {
    if execute && remediate.is_none() {
        return Err("--execute requires --remediate <recycle|reflink|hardlink>".to_string());
    }

    let scanner = Scanner::new(Arc::new(RealPlatform));
    let snapshot = scanner
        .scan_path(&path, ScanOptions::default())
        .map_err(|e| e.to_string())?;

    let params = ExactDedupeParams {
        min_size,
        hash_algo,
        ..ExactDedupeParams::default()
    };
    let cancel = AtomicBool::new(false);
    let mut report =
        find_exact_duplicates(&cancel, &snapshot, &params, None, &RealPlatform, |_| {})?;
    apply_keep_policy(&mut report, &KeepPolicy::default());

    let dry_run = !execute;
    let (plan, outcome) = if let Some(action) = remediate {
        let operations = build_operations(&report);
        let req = RemediationRequest {
            action: action.into(),
            dry_run,
            confirm_permanent: false,
            create_recycle_if_missing: false,
            scan_root: snapshot.root_path.clone(),
            operations,
        };
        let plan = plan_remediation(&req, &RealPlatform)?;
        let outcome = execute_remediation(&req, &RealPlatform, None)?;
        (Some(plan), Some(outcome))
    } else {
        (None, None)
    };

    if json {
        let payload = DedupeCliJson {
            dry_run,
            report,
            plan,
            outcome,
        };
        serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
    } else {
        Ok(format_dedupe_summary(
            &report,
            plan.as_ref(),
            outcome.as_ref(),
            dry_run,
        ))
    }
}

fn build_operations(report: &DuplicateReport) -> Vec<RemediationOp> {
    let mut ops = Vec::new();
    for group in &report.groups {
        let Some(keeper) = group
            .items
            .iter()
            .find(|item| item.is_keeper)
            .or_else(|| group.items.first())
        else {
            continue;
        };
        let targets: Vec<String> = group
            .items
            .iter()
            .filter(|item| !item.is_keeper && !item.locked_keeper && item.path != keeper.path)
            .map(|item| item.path.clone())
            .collect();
        if !targets.is_empty() {
            ops.push(RemediationOp {
                group_id: group.id.clone(),
                keeper_path: keeper.path.clone(),
                target_paths: targets,
            });
        }
    }
    ops
}

fn format_scan_summary(snap: &ScanSnapshot) -> String {
    let mut lines = vec![
        format!("Scan complete: {}", snap.root_path),
        format!(
            "  Logical size: {} ({} bytes)",
            format_bytes(snap.total_bytes),
            snap.total_bytes
        ),
        format!(
            "  Allocated:    {} ({} bytes)",
            format_bytes(snap.total_allocated),
            snap.total_allocated
        ),
        format!(
            "  Counts:       {} files, {} dirs, {} inaccessible",
            snap.total_files, snap.total_dirs, snap.inaccessible_dirs
        ),
        format!("  Duration:     {:.2}s", snap.duration_secs),
    ];
    if !snap.bloat_report.entries.is_empty() {
        lines.push("  DSM bloat:".to_string());
        for entry in &snap.bloat_report.entries {
            lines.push(format!(
                "    - {:?}: {} ({} files)",
                entry.category,
                format_bytes(entry.allocated_bytes),
                entry.file_count
            ));
        }
    }
    lines.join("\n")
}

fn format_dedupe_summary(
    report: &DuplicateReport,
    plan: Option<&RemediationPlan>,
    outcome: Option<&RemediationOutcome>,
    dry_run: bool,
) -> String {
    let mut lines = vec![
        format!("Duplicate scan: {}", report.root_path),
        format!(
            "  Groups:     {} total ({} folder, {} file)",
            report.groups_count, report.folder_groups_count, report.file_groups_count
        ),
        format!("  Duplicates: {} files", report.duplicate_files_count),
        format!(
            "  Reclaimable: {} apparent, {} physical",
            format_bytes(report.reclaimable_bytes),
            format_bytes(report.physical_reclaimable_bytes)
        ),
        format!(
            "  Hashed:     {} files (of {} examined) in {:.2}s [{}]",
            report.files_hashed,
            report.files_examined,
            report.duration_secs,
            report.hash_algo.as_str()
        ),
    ];

    if let (Some(plan), Some(outcome)) = (plan, outcome) {
        let mode = if dry_run { "DRY-RUN" } else { "EXECUTED" };
        lines.push(format!(
            "  Remediation [{mode}] ({}): eligible={}, succeeded={}, failed={}, apparent={}, physical_freed={}",
            plan.action.as_str(),
            plan.eligible_count,
            outcome.succeeded,
            outcome.failed,
            format_bytes(outcome.apparent_bytes),
            format_bytes(outcome.physical_freed_bytes),
        ));
        for warning in &plan.warnings {
            lines.push(format!("  Warning: {warning}"));
        }
    }

    lines.join("\n")
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    format!("{val:.2} {}", UNITS[idx])
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn parses_scan_and_dedupe_flags_with_dry_run_default() {
        let scan_cli = Cli::try_parse_from(["syndirstat-tui", "scan", "/volume1/media", "--json"])
            .expect("scan parses");
        match scan_cli.command {
            Commands::Scan { path, json } => {
                assert_eq!(path, PathBuf::from("/volume1/media"));
                assert!(json);
            }
            _ => panic!("expected scan command"),
        }

        let default_dedupe = Cli::try_parse_from(["syndirstat-tui", "dedupe", "/volume1/media"])
            .expect("dedupe parses");
        match default_dedupe.command {
            Commands::Dedupe {
                path,
                min_size,
                algo,
                remediate,
                execute,
                json,
            } => {
                assert_eq!(path, PathBuf::from("/volume1/media"));
                assert_eq!(min_size, 65_536);
                assert_eq!(algo, CliHashAlgo::Blake3);
                assert_eq!(remediate, None);
                assert!(!execute, "dry-run must be the default");
                assert!(!json);
            }
            _ => panic!("expected dedupe command"),
        }

        let remediate_dry = Cli::try_parse_from([
            "syndirstat-tui",
            "dedupe",
            "/volume1/media",
            "--min-size",
            "1024",
            "--algo",
            "xxh3",
            "--remediate",
            "reflink",
            "--json",
        ])
        .expect("remediate dry-run parses");
        match remediate_dry.command {
            Commands::Dedupe {
                min_size,
                algo,
                remediate,
                execute,
                json,
                ..
            } => {
                assert_eq!(min_size, 1024);
                assert_eq!(algo, CliHashAlgo::Xxh3);
                assert_eq!(remediate, Some(CliRemediationAction::Reflink));
                assert!(!execute);
                assert!(json);
            }
            _ => panic!("expected dedupe command"),
        }

        let remediate_exec = Cli::try_parse_from([
            "syndirstat-tui",
            "dedupe",
            "/volume1/media",
            "--remediate",
            "recycle",
            "--execute",
        ])
        .expect("remediate --execute parses");
        match remediate_exec.command {
            Commands::Dedupe {
                remediate, execute, ..
            } => {
                assert_eq!(remediate, Some(CliRemediationAction::Recycle));
                assert!(execute);
            }
            _ => panic!("expected dedupe command"),
        }
    }

    #[test]
    fn cli_dedupe_is_dry_run_unless_execute_flag_is_passed() {
        let tmp = TempDir::new().unwrap();
        let a_dir = tmp.path().join("a");
        let b_dir = tmp.path().join("b");
        fs::create_dir_all(&a_dir).unwrap();
        fs::create_dir_all(&b_dir).unwrap();
        let file_a = a_dir.join("dup.bin");
        let file_b = b_dir.join("dup.bin");
        fs::write(&file_a, vec![55u8; 4096]).unwrap();
        fs::write(&file_b, vec![55u8; 4096]).unwrap();

        let dry_cli = Cli::try_parse_from([
            "syndirstat-tui",
            "dedupe",
            &tmp.path().to_string_lossy(),
            "--min-size",
            "1024",
            "--remediate",
            "recycle",
            "--json",
        ])
        .unwrap();
        let dry_out = run_cli(dry_cli).unwrap();
        let dry_json: serde_json::Value = serde_json::from_str(&dry_out).unwrap();
        assert_eq!(dry_json["dry_run"], true);
        assert!(file_a.exists());
        assert!(file_b.exists());
        assert!(!tmp.path().join("#recycle").exists());

        let exec_cli = Cli::try_parse_from([
            "syndirstat-tui",
            "dedupe",
            &tmp.path().to_string_lossy(),
            "--min-size",
            "1024",
            "--remediate",
            "recycle",
            "--execute",
            "--json",
        ])
        .unwrap();
        let exec_out = run_cli(exec_cli).unwrap();
        let exec_json: serde_json::Value = serde_json::from_str(&exec_out).unwrap();
        assert_eq!(exec_json["dry_run"], false);
        assert_eq!(exec_json["outcome"]["succeeded"], 1);
        assert!(file_a.exists());
        assert!(!file_b.exists());
        assert!(tmp.path().join("#recycle/b/dup.bin").exists());
    }
}
