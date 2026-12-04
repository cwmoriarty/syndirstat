import React, { useState, useMemo, useEffect, useRef, useCallback } from 'react';
import {
  Check,
  Copy,
  FileText,
  Folder,
  History,
  Search,
  Shield,
  Sparkles,
  Square,
  X,
} from 'lucide-react';
import {
  DedupeProgress,
  DuplicateGroup,
  DuplicateItem,
  DuplicateReport,
  HashAlgo,
  JournalEntry,
  KeepPolicy,
  RemediationAction,
  RemediationOp,
  RemediationOutcome,
  TimePref,
} from '../types';
import {
  cancelDedupe,
  fetchRemediationJournal,
  findDuplicates,
  formatBytes,
  rankDuplicates,
  subscribeDedupeEvents,
} from '../api/client';
import { RemediationDrawer } from './RemediationDrawer';

interface DuplicatesViewProps {
  snapshotId?: string;
  rootPath?: string;
  scopePath?: string;
  onClearScope?: () => void;
}

const SIZE_OPTIONS = [
  { label: 'Any (> 0 B)', bytes: 1 },
  { label: 'Over 64 KB', bytes: 65536 },
  { label: 'Over 1 MB', bytes: 1024 * 1024 },
  { label: 'Over 10 MB', bytes: 10 * 1024 * 1024 },
  { label: 'Over 100 MB', bytes: 100 * 1024 * 1024 },
];

const HASH_OPTIONS: { value: HashAlgo; label: string }[] = [
  { value: 'blake3', label: 'BLAKE3' },
  { value: 'xxh3', label: 'xxHash3' },
  { value: 'sha256', label: 'SHA-256' },
];

function parseRoots(raw: string): string[] {
  return raw
    .split(/[\n,]+/)
    .map((s) => s.trim())
    .filter(Boolean);
}

function formatPoolMode(mode: string): string {
  if (mode === 'parallel_ssd' || mode === 'ssd_parallel') return 'SSD parallel';
  if (mode === 'rotational_lba' || mode === 'hdd_sequential') return 'HDD sequential (LBA)';
  if (mode === 'mixed') return 'Mixed HDD + SSD';
  return mode || '';
}

function formatStage(stage: string): string {
  if (!stage) return 'Scanning';
  return stage.charAt(0).toUpperCase() + stage.slice(1);
}

function pickKeeper(group: DuplicateGroup, selected: Set<string>): DuplicateItem | undefined {
  return (
    group.items.find((item) => !selected.has(item.path) && item.is_keeper) ||
    group.items.find((item) => !selected.has(item.path))
  );
}

export const DuplicatesView: React.FC<DuplicatesViewProps> = ({
  snapshotId,
  rootPath,
  scopePath,
  onClearScope,
}) => {
  const [minSizeBytes, setMinSizeBytes] = useState<number>(65536);
  const [hashAlgo, setHashAlgo] = useState<HashAlgo>('blake3');
  const [ignoreEadir, setIgnoreEadir] = useState<boolean>(true);
  const [detectSharedExtents, setDetectSharedExtents] = useState<boolean>(true);
  const [xattrCache, setXattrCache] = useState<boolean>(false);

  const [timePref, setTimePref] = useState<TimePref>('oldest');
  const [preferredRootsInput, setPreferredRootsInput] = useState<string>('');
  const [protectedRootsInput, setProtectedRootsInput] = useState<string>('');

  const [report, setReport] = useState<DuplicateReport | null>(null);
  const [loading, setLoading] = useState(false);
  const [ranking, setRanking] = useState(false);
  const [dedupeProgress, setDedupeProgress] = useState<DedupeProgress | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [statusNotice, setStatusNotice] = useState<string | null>(null);

  const [filterText, setFilterText] = useState('');
  const [copiedPath, setCopiedPath] = useState<string | null>(null);
  const [selectedTargets, setSelectedTargets] = useState<Record<string, Set<string>>>({});

  // Audit log dialog state
  const auditDialogRef = useRef<HTMLDialogElement | null>(null);
  const [journalEntries, setJournalEntries] = useState<JournalEntry[]>([]);
  const [journalLoading, setJournalLoading] = useState(false);
  const [journalError, setJournalError] = useState<string | null>(null);

  const currentPolicy = useCallback(
    (): KeepPolicy => ({
      preferred_roots: parseRoots(preferredRootsInput),
      protected_roots: parseRoots(protectedRootsInput),
      time_pref: timePref,
      prefer_clean_paths: true,
    }),
    [preferredRootsInput, protectedRootsInput, timePref],
  );

  // Clear stale results when switching to a different snapshot
  useEffect(() => {
    setReport(null);
    setSelectedTargets({});
    setError(null);
    setStatusNotice(null);
  }, [snapshotId]);

  // Live SSE progress stream
  useEffect(() => {
    if (!snapshotId) return;
    const unsub = subscribeDedupeEvents((prog) => {
      setDedupeProgress(prog);
    });
    return () => unsub();
  }, [snapshotId]);

  const handleRun = async () => {
    setLoading(true);
    setError(null);
    setStatusNotice(null);
    setSelectedTargets({});
    try {
      const res = await findDuplicates({
        snapshot_id: snapshotId,
        scope_path: scopePath || undefined,
        min_size: minSizeBytes,
        hash_algo: hashAlgo,
        ignore_eadir: ignoreEadir,
        detect_shared_extents: detectSharedExtents,
        xattr_cache: xattrCache,
        keep_policy: currentPolicy(),
      });
      setReport(res);
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Duplicate scan failed');
    } finally {
      setLoading(false);
    }
  };

  const handleStop = async () => {
    try {
      await cancelDedupe();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to stop scan');
    }
  };

  const handleAutoSelect = async () => {
    if (!report) return;
    setRanking(true);
    setError(null);
    try {
      const ranked = await rankDuplicates(currentPolicy());
      setReport(ranked);
      const nextSelection: Record<string, Set<string>> = {};
      for (const group of ranked.groups) {
        const targets = new Set<string>();
        let unselectedRemaining = group.items.length;
        for (const item of group.items) {
          if (!item.is_keeper && !item.locked_keeper && unselectedRemaining > 1) {
            targets.add(item.path);
            unselectedRemaining--;
          }
        }
        if (targets.size > 0) {
          nextSelection[group.id] = targets;
        }
      }
      setSelectedTargets(nextSelection);
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to rank duplicates');
    } finally {
      setRanking(false);
    }
  };

  const toggleTarget = (group: DuplicateGroup, item: DuplicateItem) => {
    if (item.locked_keeper) return;
    setSelectedTargets((prev) => {
      const current = new Set(prev[group.id] || []);
      if (current.has(item.path)) {
        current.delete(item.path);
      } else {
        const unselectedCount = group.items.filter((i) => !current.has(i.path)).length;
        if (unselectedCount <= 1) return prev;
        current.add(item.path);
      }
      const next = { ...prev };
      if (current.size === 0) {
        delete next[group.id];
      } else {
        next[group.id] = current;
      }
      return next;
    });
  };

  const handleOpenAuditLog = () => {
    auditDialogRef.current?.showModal();
    setJournalLoading(true);
    setJournalError(null);
    fetchRemediationJournal(100)
      .then(setJournalEntries)
      .catch((err: unknown) => {
        setJournalError(err instanceof Error ? err.message : 'Failed to load audit log');
      })
      .finally(() => setJournalLoading(false));
  };

  const handleCopyPath = (path: string) => {
    navigator.clipboard?.writeText(path).then(() => {
      setCopiedPath(path);
      setTimeout(() => setCopiedPath((prev) => (prev === path ? null : prev)), 1500);
    });
  };

  const selectedOperations = useMemo<RemediationOp[]>(() => {
    if (!report) return [];
    const ops: RemediationOp[] = [];
    for (const group of report.groups) {
      const selected = selectedTargets[group.id];
      if (!selected || selected.size === 0) continue;
      const keeper = pickKeeper(group, selected);
      if (!keeper) continue;
      ops.push({
        group_id: group.id,
        keeper_path: keeper.path,
        target_paths: group.items
          .filter((item) => selected.has(item.path))
          .map((item) => item.path),
      });
    }
    return ops;
  }, [report, selectedTargets]);

  const handleRemediationExecuted = (action: RemediationAction, outcome: RemediationOutcome) => {
    const succeededResults = outcome.results.filter((r) => r.succeeded);
    const succeededPaths = new Set(succeededResults.map((r) => r.target_path));
    const freedByGroup = new Map<string, number>();
    for (const r of succeededResults) {
      freedByGroup.set(r.group_id, (freedByGroup.get(r.group_id) ?? 0) + r.physical_freed_bytes);
    }

    setStatusNotice(
      `${outcome.succeeded} ${outcome.succeeded === 1 ? 'item' : 'items'} updated (${formatBytes(outcome.physical_freed_bytes)} physical freed${outcome.failed > 0 ? `, ${outcome.failed} failed` : ''}).`,
    );

    if (succeededPaths.size === 0) return;

    setSelectedTargets((prev) => {
      const next: Record<string, Set<string>> = {};
      for (const [gid, paths] of Object.entries(prev)) {
        const remaining = new Set(Array.from(paths).filter((p) => !succeededPaths.has(p)));
        if (remaining.size > 0) next[gid] = remaining;
      }
      return next;
    });

    setReport((prev) => {
      if (!prev) return prev;
      const nextGroups: DuplicateGroup[] = [];
      for (const group of prev.groups) {
        if (action === 'recycle' || action === 'delete' || action === 'hardlink') {
          const items = group.items.filter((i) => !succeededPaths.has(i.path));
          if (items.length >= 2) {
            const reclaimable = group.size * (items.length - 1);
            const freed = freedByGroup.get(group.id) ?? 0;
            const physical = group.already_reflinked
              ? 0
              : Math.min(reclaimable, Math.max(0, group.physical_reclaimable_bytes - freed));
            const hasKeeper = items.some((i) => i.is_keeper);
            nextGroups.push({
              ...group,
              items: hasKeeper
                ? items
                : items.map((i, idx) => (idx === 0 ? { ...i, is_keeper: true } : i)),
              reclaimable_bytes: reclaimable,
              physical_reclaimable_bytes: physical,
            });
          }
        } else if (action === 'reflink') {
          const groupKeepers = new Set(
            succeededResults.filter((r) => r.group_id === group.id).map((r) => r.keeper_path),
          );
          const groupTargets = new Set(
            succeededResults.filter((r) => r.group_id === group.id).map((r) => r.target_path),
          );
          if (groupKeepers.size === 0 && groupTargets.size === 0) {
            nextGroups.push(group);
            continue;
          }
          const items = group.items.map((i) =>
            groupTargets.has(i.path) || groupKeepers.has(i.path)
              ? { ...i, shared_extents: true }
              : i,
          );
          const allShared = items.every((i) => i.shared_extents);
          const alreadyReflinked = group.already_reflinked || allShared;
          const freed = freedByGroup.get(group.id) ?? 0;
          const physical = alreadyReflinked
            ? 0
            : Math.max(0, group.physical_reclaimable_bytes - freed);
          nextGroups.push({
            ...group,
            items,
            already_reflinked: alreadyReflinked,
            physical_reclaimable_bytes: physical,
          });
        } else {
          nextGroups.push(group);
        }
      }
      const folderCount = nextGroups.filter((g) => g.kind === 'folder').length;
      const fileCount = nextGroups.filter((g) => g.kind === 'file').length;
      return {
        ...prev,
        groups: nextGroups,
        groups_count: nextGroups.length,
        folder_groups_count: folderCount,
        file_groups_count: fileCount,
        duplicate_files_count: nextGroups.reduce((s, g) => s + Math.max(0, g.items.length - 1), 0),
        reclaimable_bytes: nextGroups.reduce((s, g) => s + g.reclaimable_bytes, 0),
        physical_reclaimable_bytes: nextGroups.reduce(
          (s, g) => s + (g.already_reflinked ? 0 : g.physical_reclaimable_bytes),
          0,
        ),
      };
    });
  };

  const visibleGroups = useMemo(() => {
    if (!report) return [];
    const q = filterText.trim().toLowerCase();
    if (!q) return report.groups;
    return report.groups.filter((g) =>
      g.items.some((f) => f.name.toLowerCase().includes(q) || f.path.toLowerCase().includes(q)),
    );
  }, [report, filterText]);

  if (!snapshotId) {
    return (
      <div className="empty-state">
        <Copy size={28} strokeWidth={1.5} aria-hidden="true" />
        <div className="empty-state-title">No scan loaded</div>
        <div className="empty-state-desc">
          Run a scan first, then check for duplicate files and folders.
        </div>
      </div>
    );
  }

  const showProgress = loading || Boolean(dedupeProgress?.active);
  const progressTotal = dedupeProgress?.files_total ?? 0;
  const progressDone = dedupeProgress?.files_done ?? 0;

  return (
    <div className="table-view-container">
      <div className="table-filter-bar">
        {scopePath && (
          <span className="chip chip-active mono" title={`Scoped to ${scopePath}`}>
            <span>Scope: {scopePath}</span>
            {onClearScope && (
              <button
                type="button"
                className="chip-remove"
                onClick={onClearScope}
                disabled={loading}
                aria-label="Clear scope path"
              >
                <X size={12} strokeWidth={1.75} aria-hidden="true" />
              </button>
            )}
          </span>
        )}

        <select
          className="dsm-select"
          aria-label="Minimum duplicate size"
          value={minSizeBytes}
          onChange={(e) => setMinSizeBytes(Number(e.target.value))}
          disabled={loading}
        >
          {SIZE_OPTIONS.map((opt) => (
            <option key={opt.bytes} value={opt.bytes}>
              {opt.label}
            </option>
          ))}
        </select>

        <select
          className="dsm-select"
          aria-label="Hash algorithm"
          value={hashAlgo}
          onChange={(e) => setHashAlgo(e.target.value as HashAlgo)}
          disabled={loading}
        >
          {HASH_OPTIONS.map((opt) => (
            <option key={opt.value} value={opt.value}>
              {opt.label}
            </option>
          ))}
        </select>

        <label className="dsm-check-label">
          <input
            type="checkbox"
            checked={ignoreEadir}
            onChange={(e) => setIgnoreEadir(e.target.checked)}
            disabled={loading}
          />
          <span>Ignore @eaDir</span>
        </label>

        <label className="dsm-check-label">
          <input
            type="checkbox"
            checked={detectSharedExtents}
            onChange={(e) => setDetectSharedExtents(e.target.checked)}
            disabled={loading}
          />
          <span>Shared extents</span>
        </label>

        <label className="dsm-check-label">
          <input
            type="checkbox"
            checked={xattrCache}
            onChange={(e) => setXattrCache(e.target.checked)}
            disabled={loading}
          />
          <span>xattr cache</span>
        </label>

        {loading ? (
          <button type="button" className="dsm-btn dsm-btn-danger" onClick={handleStop}>
            <Square size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>Stop</span>
          </button>
        ) : (
          <button type="button" className="dsm-btn dsm-btn-primary" onClick={handleRun}>
            <Search size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>Scan duplicates</span>
          </button>
        )}

        <button
          type="button"
          className="dsm-btn"
          style={{ marginLeft: 'auto' }}
          onClick={handleOpenAuditLog}
        >
          <History size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>Audit log</span>
        </button>
      </div>

      {showProgress && (
        <div className="dedupe-progress-bar" role="status" aria-live="polite">
          <div className="dedupe-progress-meta tabular">
            <span className="live-dot" aria-hidden="true" />
            <strong>{formatStage(dedupeProgress?.stage || 'starting')}</strong>
            {progressTotal > 0 && (
              <span>
                {progressDone.toLocaleString()} / {progressTotal.toLocaleString()} files
              </span>
            )}
            {(dedupeProgress?.bytes_hashed ?? 0) > 0 && (
              <span className="text-secondary">
                {formatBytes(dedupeProgress!.bytes_hashed)} hashed
              </span>
            )}
            {dedupeProgress?.pool_mode && (
              <span className="dsm-badge">{formatPoolMode(dedupeProgress.pool_mode)}</span>
            )}
          </div>
          <progress
            className="dedupe-progress-track"
            max={progressTotal > 0 ? progressTotal : undefined}
            value={progressTotal > 0 ? Math.min(progressDone, progressTotal) : undefined}
          />
        </div>
      )}

      {report && (
        <div className="keep-rule-bar">
          <label className="keep-rule-field">
            <span className="tb-label">Keep</span>
            <select
              className="dsm-select"
              aria-label="Keep rule time preference"
              value={timePref}
              onChange={(e) => setTimePref(e.target.value as TimePref)}
              disabled={ranking || loading}
            >
              <option value="oldest">Oldest</option>
              <option value="newest">Newest</option>
            </select>
          </label>

          <label className="keep-rule-field keep-rule-grow">
            <span className="tb-label">Preferred roots</span>
            <input
              type="text"
              className="dsm-input mono"
              placeholder="/volume1/Archive, /volume1/Master"
              value={preferredRootsInput}
              onChange={(e) => setPreferredRootsInput(e.target.value)}
              disabled={ranking || loading}
            />
          </label>

          <label className="keep-rule-field keep-rule-grow">
            <span className="tb-label">Protected roots</span>
            <input
              type="text"
              className="dsm-input mono"
              placeholder="/volume1/Backups"
              value={protectedRootsInput}
              onChange={(e) => setProtectedRootsInput(e.target.value)}
              disabled={ranking || loading}
            />
          </label>

          <button
            type="button"
            className="dsm-btn"
            onClick={handleAutoSelect}
            disabled={ranking || loading || report.groups.length === 0}
          >
            <Sparkles size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>{ranking ? 'Ranking' : 'Auto-select'}</span>
          </button>

          <input
            type="search"
            data-view-search
            className="dsm-input"
            style={{ width: '200px' }}
            placeholder="Filter duplicate paths"
            aria-label="Filter duplicate paths"
            value={filterText}
            onChange={(e) => setFilterText(e.target.value)}
          />
        </div>
      )}

      <div className="history-container" style={{ paddingBottom: selectedOperations.length > 0 ? '132px' : '24px' }}>
        {error && (
          <div className="error-banner" role="alert">
            {error}
          </div>
        )}

        {statusNotice && (
          <div className="app-banner app-banner-info" style={{ borderRadius: 'var(--radius-md)' }} role="status">
            <span>{statusNotice}</span>
            <button
              type="button"
              className="dsm-btn dsm-btn-sm"
              onClick={() => setStatusNotice(null)}
              aria-label="Dismiss notice"
            >
              <X size={13} strokeWidth={1.5} />
            </button>
          </div>
        )}

        {!report && !loading && (
          <div className="panel-box">
            <h3>Find duplicate files and folders</h3>
            <p className="text-secondary" style={{ maxWidth: '640px' }}>
              Scans <span className="mono">{scopePath || rootPath}</span> by exact size and{' '}
              {HASH_OPTIONS.find((h) => h.value === hashAlgo)?.label} hash, rolling up identical
              subfolders together. No files change until you run remediation.
            </p>
          </div>
        )}

        {report && (
          <>
            <div className="diff-stats-strip" style={{ marginBottom: 0 }}>
              <div className="diff-stat-item">
                <span>Physical reclaimable</span>
                <strong className={report.physical_reclaimable_bytes > 0 ? 'text-warn' : 'text-positive'}>
                  {formatBytes(report.physical_reclaimable_bytes)}
                </strong>
              </div>
              <div className="diff-stat-item">
                <span>Apparent reclaimable</span>
                <strong>{formatBytes(report.reclaimable_bytes)}</strong>
              </div>
              <div className="diff-stat-item">
                <span>Groups</span>
                <strong>
                  {report.groups_count.toLocaleString()}
                  <span className="text-muted" style={{ fontSize: '12px', fontWeight: 400 }}>
                    {' '}
                    ({report.folder_groups_count} folder · {report.file_groups_count} file)
                  </span>
                </strong>
              </div>
              <div className="diff-stat-item">
                <span>Redundant copies</span>
                <strong>{report.duplicate_files_count.toLocaleString()}</strong>
              </div>
              <div className="diff-stat-item">
                <span>Hashed · Duration</span>
                <strong>
                  {report.files_hashed.toLocaleString()} / {report.files_examined.toLocaleString()} ·{' '}
                  {report.duration_secs.toFixed(2)}s
                </strong>
              </div>
            </div>

            {visibleGroups.length === 0 ? (
              <div className="panel-box">
                <p className="text-secondary">
                  {report.groups_count === 0
                    ? 'No duplicates found at or above the selected size threshold.'
                    : 'No duplicate groups match the current filter.'}
                </p>
              </div>
            ) : (
              <div className="dup-group-list">
                {visibleGroups.map((group) => {
                  const selectedSet = selectedTargets[group.id] || new Set<string>();
                  const unselectedCount = group.items.filter((i) => !selectedSet.has(i.path)).length;
                  const keeper = pickKeeper(group, selectedSet);

                  return (
                    <div key={group.id} className="dup-group-card">
                      <div className="dup-group-head">
                        <div className="dup-group-meta">
                          <span className={`dsm-badge ${group.kind === 'folder' ? 'dsm-badge-accent' : ''}`}>
                            {group.kind === 'folder' ? (
                              <Folder size={12} strokeWidth={1.75} aria-hidden="true" />
                            ) : (
                              <FileText size={12} strokeWidth={1.75} aria-hidden="true" />
                            )}
                            <span>{group.kind === 'folder' ? 'Folder' : 'File'}</span>
                          </span>
                          <strong className="tabular">{formatBytes(group.size)} each</strong>
                          <span className="text-muted">·</span>
                          <span className="tabular text-secondary">{group.items.length} copies</span>
                          <span className="text-muted">·</span>
                          <span className="tabular text-warn">
                            {formatBytes(group.physical_reclaimable_bytes)} reclaimable
                          </span>
                          {group.already_reflinked && (
                            <span className="dsm-badge dsm-badge-positive">Shared Btrfs extents</span>
                          )}
                        </div>
                        <span className="mono text-muted" style={{ fontSize: '11px' }} title={group.hash}>
                          {report.hash_algo}:{group.hash.slice(0, 16)}
                        </span>
                      </div>

                      <div className="dup-file-list">
                        {group.items.map((item) => {
                          const isChecked = selectedSet.has(item.path);
                          const isLastUnselected = !isChecked && unselectedCount <= 1;
                          const isDisabled = item.locked_keeper || isLastUnselected;
                          const isEffectiveKeeper = !isChecked && keeper?.path === item.path;

                          return (
                            <div
                              key={item.path}
                              className={`dup-file-row ${isChecked ? 'dup-file-row-selected' : ''}`}
                            >
                              <input
                                type="checkbox"
                                checked={isChecked}
                                disabled={isDisabled}
                                onChange={() => toggleTarget(group, item)}
                                aria-label={`Select ${item.path} for remediation`}
                                title={
                                  item.locked_keeper
                                    ? 'Protected root cannot be targeted'
                                    : isLastUnselected
                                      ? 'At least one copy must stay unselected'
                                      : 'Select as remediation target'
                                }
                              />

                              <span className="mono dup-file-path" title={item.path}>
                                {item.path}
                              </span>

                              <div className="dup-item-badges">
                                {item.locked_keeper && (
                                  <span className="dsm-badge dsm-badge-accent">
                                    <Shield size={11} strokeWidth={1.75} aria-hidden="true" />
                                    <span>Protected</span>
                                  </span>
                                )}
                                {!isChecked && (item.is_keeper || isEffectiveKeeper) && (
                                  <span className="dsm-badge dsm-badge-positive">Keep</span>
                                )}
                                {item.in_recycle && (
                                  <span className="dsm-badge dsm-badge-warn">#recycle</span>
                                )}
                                {item.shared_extents && !group.already_reflinked && (
                                  <span className="dsm-badge">Shared extents</span>
                                )}
                              </div>

                              <span className="tabular text-muted" style={{ fontSize: '12px', flexShrink: 0 }}>
                                {item.mtime ? new Date(item.mtime * 1000).toLocaleDateString() : '—'}
                              </span>

                              <button
                                type="button"
                                className="dsm-btn dsm-btn-sm"
                                onClick={() => handleCopyPath(item.path)}
                                aria-label={`Copy path ${item.path}`}
                                title="Copy path"
                              >
                                {copiedPath === item.path ? (
                                  <Check size={12} aria-hidden="true" />
                                ) : (
                                  <Copy size={12} aria-hidden="true" />
                                )}
                                <span>{copiedPath === item.path ? 'Copied' : 'Copy'}</span>
                              </button>
                            </div>
                          );
                        })}
                      </div>
                    </div>
                  );
                })}
              </div>
            )}
          </>
        )}
      </div>

      <RemediationDrawer
        operations={selectedOperations}
        scanRoot={report?.root_path || rootPath || ''}
        onClearSelection={() => setSelectedTargets({})}
        onExecuted={handleRemediationExecuted}
      />

      <dialog
        ref={auditDialogRef}
        aria-labelledby="audit-log-title"
        className="dsm-dialog"
      >
        <div className="dsm-dialog-head">
          <h1 id="audit-log-title" className="dsm-dialog-title">
            Audit log
          </h1>
          <form method="dialog">
            <button type="submit" className="dsm-btn dsm-btn-sm" autoFocus>
              Close
            </button>
          </form>
        </div>

        <div className="dsm-dialog-body">
          {journalLoading && <p className="text-secondary">Loading audit log…</p>}
          {journalError && (
            <div className="error-banner" role="alert" style={{ marginTop: 0 }}>
              {journalError}
            </div>
          )}
          {!journalLoading && !journalError && journalEntries.length === 0 && (
            <p className="text-secondary">No remediation actions recorded yet.</p>
          )}
          {!journalLoading && journalEntries.length > 0 && (
            <div className="table-scroll-wrapper" style={{ maxHeight: '58vh' }}>
              <table className="dsm-table">
                <thead>
                  <tr>
                    <th>Time</th>
                    <th>Action</th>
                    <th>Target</th>
                    <th>Keeper / Destination</th>
                    <th className="num">Freed</th>
                    <th>Status</th>
                  </tr>
                </thead>
                <tbody>
                  {journalEntries.map((entry, idx) => (
                    <tr key={entry.id ?? idx}>
                      <td className="tabular text-secondary">
                        {new Date(entry.created_at).toLocaleString()}
                      </td>
                      <td>
                        <span className="dsm-badge">
                          {entry.action}
                          {entry.dry_run ? ' (dry)' : ''}
                        </span>
                      </td>
                      <td
                        className="mono"
                        style={{ maxWidth: '240px', overflow: 'hidden', textOverflow: 'ellipsis' }}
                        title={entry.target_path}
                      >
                        {entry.target_path}
                      </td>
                      <td
                        className="mono text-secondary"
                        style={{ maxWidth: '240px', overflow: 'hidden', textOverflow: 'ellipsis' }}
                        title={entry.dest_path || entry.keeper_path}
                      >
                        {entry.dest_path || entry.keeper_path}
                      </td>
                      <td className="num tabular">{formatBytes(entry.physical_freed_bytes)}</td>
                      <td>
                        {entry.status === 'succeeded' || entry.status === 'ok' ? (
                          <span className="text-positive">{entry.status}</span>
                        ) : entry.status === 'dry_run' ? (
                          <span className="text-secondary">{entry.status}</span>
                        ) : entry.status === 'skipped' ? (
                          <span className="text-warn" title={entry.error || undefined}>
                            {entry.error || entry.status}
                          </span>
                        ) : (
                          <span className="text-danger" title={entry.error || undefined}>
                            {entry.error || entry.status}
                          </span>
                        )}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </div>
      </dialog>
    </div>
  );
};
