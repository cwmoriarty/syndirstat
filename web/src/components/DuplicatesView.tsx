import React, { useState, useMemo, useEffect, useRef, useCallback } from 'react';
import {
  AlertTriangle,
  Archive,
  Check,
  Columns2,
  Copy,
  FileText,
  Film,
  Folder,
  History,
  Image as ImageIcon,
  Search,
  Shield,
  Sparkles,
  Square,
  X,
} from 'lucide-react';
import {
  ArchiveMode,
  DedupeGroupKind,
  DedupeMode,
  DedupeProgress,
  DuplicateGroup,
  DuplicateItem,
  DuplicateReport,
  DuplicatesRequest,
  HashAlgo,
  HwAccelMode,
  ImageHashType,
  JournalEntry,
  KeepPolicy,
  MediaCapabilities,
  RemediationAction,
  RemediationOp,
  RemediationOutcome,
  TimePref,
} from '../types';
import {
  cancelDedupe,
  fetchMediaCapabilities,
  fetchRemediationJournal,
  findDuplicates,
  formatBytes,
  getMediaVideoStoryboardUrl,
  rankDuplicates,
  subscribeDedupeEvents,
} from '../api/client';
import { RemediationDrawer } from './RemediationDrawer';
import { ImageDiffLoupe } from './ImageDiffLoupe';
import { DualVideoReviewer, formatMmSs } from './DualVideoReviewer';

interface DuplicatesViewProps {
  snapshotId?: string;
  rootPath?: string;
  scopePath?: string;
  onClearScope?: () => void;
}

const MODE_OPTIONS: { value: DedupeMode; label: string }[] = [
  { value: 'exact', label: 'Exact' },
  { value: 'image', label: 'Images' },
  { value: 'video', label: 'Videos' },
  { value: 'archive', label: 'Archives' },
];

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

const IMAGE_HASH_OPTIONS: { value: ImageHashType; label: string }[] = [
  { value: 'p_hash', label: 'pHash' },
  { value: 'd_hash', label: 'dHash' },
  { value: 'w_hash', label: 'wHash' },
  { value: 'haar', label: 'Haar' },
  { value: 'cnn', label: 'CNN' },
];

const HWACCEL_OPTIONS: { value: HwAccelMode; label: string }[] = [
  { value: 'auto', label: 'Auto' },
  { value: 'vaapi', label: 'VA-API' },
  { value: 'qsv', label: 'QSV' },
  { value: 'none', label: 'Software' },
];

const ARCHIVE_MODE_OPTIONS: { value: ArchiveMode; label: string }[] = [
  { value: 'header_crc_xray', label: 'Header CRC X-Ray' },
  { value: 'deep_stream', label: 'Deep Stream' },
  { value: 'whole_only', label: 'Whole Files Only' },
];

const PAGE_SIZE = 100;

const DATE_FORMATTER = new Intl.DateTimeFormat(undefined, {
  year: 'numeric',
  month: 'short',
  day: 'numeric',
});

const DATE_TIME_FORMATTER = new Intl.DateTimeFormat(undefined, {
  dateStyle: 'medium',
  timeStyle: 'short',
});

function parseClampedInt(raw: string, fallback: number, min: number, max: number): number {
  if (raw.trim() === '') return fallback;
  const n = Number(raw);
  if (!Number.isFinite(n)) return fallback;
  return Math.min(max, Math.max(min, Math.round(n)));
}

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

function isItemProtected(item: DuplicateItem): boolean {
  return Boolean(item.locked_keeper || item.virtual_archive_entry);
}

const VideoStoryboardStrip: React.FC<{ path: string; onClick?: () => void }> = ({
  path,
  onClick,
}) => {
  const [hidden, setHidden] = useState(false);

  useEffect(() => {
    setHidden(false);
  }, [path]);

  if (hidden) return null;

  const img = (
    <img
      className="dup-storyboard-img"
      loading="lazy"
      decoding="async"
      src={getMediaVideoStoryboardUrl(path, 5)}
      alt={`5-frame video storyboard preview for ${path}`}
      onError={() => setHidden(true)}
    />
  );

  return (
    <div className="dup-storyboard-row">
      {onClick ? (
        <button
          type="button"
          className="dup-storyboard-btn"
          onClick={onClick}
          aria-label={`Open Dual Video Reviewer for ${path}`}
          title="Open Dual Video Reviewer"
        >
          {img}
        </button>
      ) : (
        img
      )}
    </div>
  );
};

function groupKindBadge(kind: DedupeGroupKind): { label: string; icon: React.ReactNode } {
  switch (kind) {
    case 'folder':
      return { label: 'Folder', icon: <Folder size={12} strokeWidth={1.75} aria-hidden="true" /> };
    case 'image':
      return { label: 'Image', icon: <ImageIcon size={12} strokeWidth={1.75} aria-hidden="true" /> };
    case 'video':
      return { label: 'Video', icon: <Film size={12} strokeWidth={1.75} aria-hidden="true" /> };
    case 'archive_entry':
      return { label: 'Archive entry', icon: <Archive size={12} strokeWidth={1.75} aria-hidden="true" /> };
    default:
      return { label: 'File', icon: <FileText size={12} strokeWidth={1.75} aria-hidden="true" /> };
  }
}

export const DuplicatesView: React.FC<DuplicatesViewProps> = ({
  snapshotId,
  rootPath,
  scopePath,
  onClearScope,
}) => {
  const [mode, setMode] = useState<DedupeMode>('exact');

  // Exact mode controls
  const [minSizeBytes, setMinSizeBytes] = useState<number>(65536);
  const [hashAlgo, setHashAlgo] = useState<HashAlgo>('blake3');
  const [ignoreEadir, setIgnoreEadir] = useState<boolean>(true);
  const [detectSharedExtents, setDetectSharedExtents] = useState<boolean>(true);
  const [xattrCache, setXattrCache] = useState<boolean>(false);

  // Image mode controls
  const [imgHashType, setImgHashType] = useState<ImageHashType>('p_hash');
  const [imgHashBits, setImgHashBits] = useState<number>(256);
  const [imgSimilarityPct, setImgSimilarityPct] = useState<number>(95);
  const [flagCorruptJpeg, setFlagCorruptJpeg] = useState<boolean>(true);

  // Video mode controls
  const [vidDurationTolPct, setVidDurationTolPct] = useState<number>(5);
  const [vidCutEnds, setVidCutEnds] = useState<boolean>(true);
  const [vidPartialClips, setVidPartialClips] = useState<boolean>(false);
  const [vidMinClipRatioInput, setVidMinClipRatioInput] = useState<string>('10');
  const [vidAudioSimInput, setVidAudioSimInput] = useState<string>('80');
  const [vidHwAccel, setVidHwAccel] = useState<HwAccelMode>('auto');
  const [mediaCaps, setMediaCaps] = useState<MediaCapabilities | null>(null);

  // Archive mode controls
  const [archMode, setArchMode] = useState<ArchiveMode>('header_crc_xray');
  const [archNestedDepth, setArchNestedDepth] = useState<number>(1);
  const [archMaxRamInput, setArchMaxRamInput] = useState<string>('256');

  // Keep policy controls
  const [timePref, setTimePref] = useState<TimePref>('oldest');
  const [preferredRootsInput, setPreferredRootsInput] = useState<string>('');
  const [protectedRootsInput, setProtectedRootsInput] = useState<string>('');

  // Results & UI state (cached per DedupeMode so switching tabs preserves results & selections)
  const [reportsByMode, setReportsByMode] = useState<Partial<Record<DedupeMode, DuplicateReport>>>({});
  const [selectionsByMode, setSelectionsByMode] = useState<
    Partial<Record<DedupeMode, Record<string, Set<string>>>>
  >({});
  const [loading, setLoading] = useState(false);
  const [ranking, setRanking] = useState(false);
  const [dedupeProgress, setDedupeProgress] = useState<DedupeProgress | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [statusNotice, setStatusNotice] = useState<string | null>(null);

  const [filterText, setFilterText] = useState('');
  const [visibleLimit, setVisibleLimit] = useState<number>(PAGE_SIZE);
  const [copiedPath, setCopiedPath] = useState<string | null>(null);

  const report = reportsByMode[mode] ?? null;
  const selectedTargets = useMemo(() => selectionsByMode[mode] ?? {}, [selectionsByMode, mode]);

  const setReportForMode = useCallback(
    (
      targetMode: DedupeMode,
      updater: DuplicateReport | null | ((prev: DuplicateReport | null) => DuplicateReport | null),
    ) => {
      setReportsByMode((prev) => {
        const current = prev[targetMode] ?? null;
        const nextVal = typeof updater === 'function' ? updater(current) : updater;
        const next = { ...prev };
        if (nextVal) {
          next[targetMode] = nextVal;
        } else {
          delete next[targetMode];
        }
        return next;
      });
    },
    [],
  );

  const setSelectedTargetsForMode = useCallback(
    (
      targetMode: DedupeMode,
      updater:
        | Record<string, Set<string>>
        | ((prev: Record<string, Set<string>>) => Record<string, Set<string>>),
    ) => {
      setSelectionsByMode((prev) => {
        const current = prev[targetMode] ?? {};
        const nextVal = typeof updater === 'function' ? updater(current) : updater;
        return { ...prev, [targetMode]: nextVal };
      });
    },
    [],
  );

  // Media compare modals
  const [loupeGroup, setLoupeGroup] = useState<DuplicateGroup | null>(null);
  const [videoGroup, setVideoGroup] = useState<DuplicateGroup | null>(null);

  // Audit log dialog state
  const auditDialogRef = useRef<HTMLDialogElement | null>(null);
  const auditCloseBtnRef = useRef<HTMLButtonElement | null>(null);
  const auditBackdropDownRef = useRef(false);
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

  // Fetch media capabilities in both image and video modes (and on initial mount)
  const hasMediaCaps = mediaCaps !== null;
  useEffect(() => {
    if (!snapshotId) return;
    if (hasMediaCaps) return;
    let mounted = true;
    fetchMediaCapabilities()
      .then((caps) => {
        if (mounted) setMediaCaps(caps);
      })
      .catch(() => {
        if (mounted) setMediaCaps(null);
      });
    return () => {
      mounted = false;
    };
  }, [snapshotId, mode, hasMediaCaps]);

  // Clear stale results when switching to a different snapshot
  useEffect(() => {
    setReportsByMode({});
    setSelectionsByMode({});
    setError(null);
    setStatusNotice(null);
    setLoupeGroup(null);
    setVideoGroup(null);
    setVisibleLimit(PAGE_SIZE);
  }, [snapshotId]);

  useEffect(() => {
    setVisibleLimit(PAGE_SIZE);
  }, [filterText, mode]);

  // Live SSE progress stream
  useEffect(() => {
    if (!snapshotId) return;
    const unsub = subscribeDedupeEvents((prog) => {
      setDedupeProgress(prog);
    });
    return () => unsub();
  }, [snapshotId]);

  const isScanning = loading || Boolean(dedupeProgress?.active);

  const handleModeChange = (nextMode: DedupeMode) => {
    if (nextMode === mode || isScanning) return;
    setMode(nextMode);
    setError(null);
    setStatusNotice(null);
    setLoupeGroup(null);
    setVideoGroup(null);
  };

  const handleRun = async () => {
    const scanMode = mode;
    if (scanMode === 'video' && mediaCaps && !mediaCaps.ffmpeg_available) return;

    const minClipRatioPct = parseClampedInt(vidMinClipRatioInput, 10, 1, 100);
    const audioSimPct = parseClampedInt(vidAudioSimInput, 80, 50, 100);
    const maxArchiveRamMb = parseClampedInt(archMaxRamInput, 256, 64, 4096);
    setVidMinClipRatioInput(String(minClipRatioPct));
    setVidAudioSimInput(String(audioSimPct));
    setArchMaxRamInput(String(maxArchiveRamMb));

    setLoading(true);
    setError(null);
    setStatusNotice(null);
    setSelectedTargetsForMode(scanMode, {});
    setLoupeGroup(null);
    setVideoGroup(null);
    setVisibleLimit(PAGE_SIZE);

    const payload: DuplicatesRequest = {
      snapshot_id: snapshotId,
      scope_path: scopePath || undefined,
      mode: scanMode,
      keep_policy: currentPolicy(),
    };

    if (scanMode === 'exact') {
      payload.min_size = minSizeBytes;
      payload.hash_algo = hashAlgo;
      payload.ignore_eadir = ignoreEadir;
      payload.detect_shared_extents = detectSharedExtents;
      payload.xattr_cache = xattrCache;
    } else if (scanMode === 'image') {
      payload.image_params = {
        scope_path: scopePath || undefined,
        hash_type: imgHashType,
        hash_bits: imgHashBits,
        similarity_pct: imgSimilarityPct,
        flag_corrupt_jpeg: flagCorruptJpeg,
        ignore_eadir: ignoreEadir,
      };
    } else if (scanMode === 'video') {
      payload.video_params = {
        scope_path: scopePath || undefined,
        duration_tolerance_pct: vidDurationTolPct,
        cut_ends: vidCutEnds,
        enable_partial_clips: vidPartialClips,
        min_clip_ratio_pct: minClipRatioPct,
        audio_sim_pct: audioSimPct,
        hwaccel: vidHwAccel,
        ignore_eadir: ignoreEadir,
      };
    } else if (scanMode === 'archive') {
      payload.archive_params = {
        scope_path: scopePath || undefined,
        archive_mode: archMode,
        nested_depth: archNestedDepth,
        max_archive_ram_mb: maxArchiveRamMb,
        ignore_eadir: ignoreEadir,
      };
    }

    try {
      const res = await findDuplicates(payload);
      setReportForMode(scanMode, res);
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
    const activeMode = mode;
    setRanking(true);
    setError(null);
    try {
      const ranked = await rankDuplicates(currentPolicy());
      setReportForMode(activeMode, ranked);
      const nextSelection: Record<string, Set<string>> = {};
      for (const group of ranked.groups) {
        const targets = new Set<string>();
        let unselectedRemaining = group.items.length;
        for (const item of group.items) {
          if (!item.is_keeper && !isItemProtected(item) && unselectedRemaining > 1) {
            targets.add(item.path);
            unselectedRemaining--;
          }
        }
        if (targets.size > 0) {
          nextSelection[group.id] = targets;
        }
      }
      setSelectedTargetsForMode(activeMode, nextSelection);
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to rank duplicates');
    } finally {
      setRanking(false);
    }
  };

  const toggleTarget = (group: DuplicateGroup, item: DuplicateItem) => {
    if (isItemProtected(item)) return;
    setSelectedTargetsForMode(mode, (prev) => {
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
    auditCloseBtnRef.current?.focus();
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
      const targetPaths = group.items
        .filter((item) => selected.has(item.path) && !item.virtual_archive_entry)
        .map((item) => item.path);
      if (targetPaths.length === 0) continue;
      ops.push({
        group_id: group.id,
        keeper_path: keeper.path,
        target_paths: targetPaths,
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

    setSelectedTargetsForMode(mode, (prev) => {
      const next: Record<string, Set<string>> = {};
      for (const [gid, paths] of Object.entries(prev)) {
        const remaining = new Set(Array.from(paths).filter((p) => !succeededPaths.has(p)));
        if (remaining.size > 0) next[gid] = remaining;
      }
      return next;
    });

    setReportForMode(mode, (prev) => {
      if (!prev) return prev;
      const nextGroups: DuplicateGroup[] = [];
      for (const group of prev.groups) {
        if (action === 'recycle' || action === 'delete' || action === 'hardlink') {
          const items = group.items.filter((i) => !succeededPaths.has(i.path));
          if (items.length >= 2) {
            const hasKeeper = items.some((i) => i.is_keeper);
            const normalizedItems = hasKeeper
              ? items
              : items.map((i, idx) => (idx === 0 ? { ...i, is_keeper: true } : i));
            const keeperItem = normalizedItems.find((i) => i.is_keeper) ?? normalizedItems[0];
            const reclaimable =
              group.kind === 'image' || group.kind === 'video'
                ? normalizedItems
                    .filter((i) => i.path !== keeperItem.path)
                    .reduce((s, i) => s + i.size, 0)
                : group.size * (normalizedItems.length - 1);
            const freed = freedByGroup.get(group.id) ?? 0;
            const physical = group.already_reflinked
              ? 0
              : Math.min(reclaimable, Math.max(0, group.physical_reclaimable_bytes - freed));
            nextGroups.push({
              ...group,
              items: normalizedItems,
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
      const fileCount = nextGroups.filter((g) => g.kind !== 'folder').length;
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

  const displayedGroups = useMemo(
    () => visibleGroups.slice(0, visibleLimit),
    [visibleGroups, visibleLimit],
  );

  if (!snapshotId) {
    return (
      <div className="empty-state">
        <Copy size={28} strokeWidth={1.5} aria-hidden="true" />
        <div className="empty-state-title">No scan loaded</div>
        <div className="empty-state-desc">
          Run a scan first, then check for duplicate files, media, and archives.
        </div>
      </div>
    );
  }

  const videoMissingFfmpeg = mode === 'video' && Boolean(mediaCaps && !mediaCaps.ffmpeg_available);
  const progressTotal = dedupeProgress?.files_total ?? 0;
  const progressDone = dedupeProgress?.files_done ?? 0;

  return (
    <div className="table-view-container">
      <div className="table-filter-bar">
        <div className="seg-control" role="group" aria-label="Duplicate scan tier">
          {MODE_OPTIONS.map((opt) => (
            <button
              key={opt.value}
              type="button"
              className={`seg-btn ${mode === opt.value ? 'active' : ''}`}
              aria-pressed={mode === opt.value}
              onClick={() => handleModeChange(opt.value)}
              disabled={isScanning}
            >
              {opt.label}
            </button>
          ))}
        </div>

        {scopePath && (
          <span className="chip chip-active mono" title={`Scoped to ${scopePath}`}>
            <span>Scope: {scopePath}</span>
            {onClearScope && (
              <button
                type="button"
                className="chip-remove"
                onClick={onClearScope}
                disabled={isScanning}
                aria-label="Clear scope path"
              >
                <X size={12} strokeWidth={1.75} aria-hidden="true" />
              </button>
            )}
          </span>
        )}

        {mode === 'exact' && (
          <>
            <select
              className="dsm-select"
              aria-label="Minimum duplicate size"
              value={minSizeBytes}
              onChange={(e) => setMinSizeBytes(Number(e.target.value))}
              disabled={isScanning}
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
              disabled={isScanning}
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
                checked={detectSharedExtents}
                onChange={(e) => setDetectSharedExtents(e.target.checked)}
                disabled={isScanning}
              />
              <span>Shared extents</span>
            </label>

            <label className="dsm-check-label">
              <input
                type="checkbox"
                checked={xattrCache}
                onChange={(e) => setXattrCache(e.target.checked)}
                disabled={isScanning}
              />
              <span>xattr cache</span>
            </label>
          </>
        )}

        {mode === 'image' && (
          <>
            <label className="keep-rule-field">
              <span className="tb-label">Hash</span>
              <select
                className="dsm-select"
                aria-label="Image hash algorithm"
                value={imgHashType}
                onChange={(e) => setImgHashType(e.target.value as ImageHashType)}
                disabled={isScanning}
              >
                {IMAGE_HASH_OPTIONS.map((opt) => (
                  <option key={opt.value} value={opt.value}>
                    {opt.label}
                  </option>
                ))}
              </select>
            </label>

            {imgHashType === 'cnn' && (
              <span
                className={`dsm-badge ${mediaCaps?.onnx_model_available ? 'dsm-badge-positive' : ''}`}
                title={
                  mediaCaps?.onnx_model_available
                    ? 'Using bundled MobileNetV3 ONNX image embeddings'
                    : 'ONNX model unavailable; using built-in Spatial Color+HOG fallback'
                }
              >
                {mediaCaps?.onnx_model_available ? 'MobileNetV3 ONNX' : 'Spatial Color+HOG'}
              </span>
            )}

            <label className="keep-rule-field">
              <span className="tb-label">Bits</span>
              <select
                className="dsm-select"
                aria-label="Image hash bit length"
                value={imgHashBits}
                onChange={(e) => setImgHashBits(Number(e.target.value))}
                disabled={isScanning}
              >
                <option value={64}>64-bit</option>
                <option value={256}>256-bit</option>
              </select>
            </label>

            <label className="keep-rule-field">
              <span className="tb-label">Similarity</span>
              <input
                type="range"
                aria-label="Image similarity threshold percentage"
                min={85}
                max={100}
                step={1}
                value={imgSimilarityPct}
                onChange={(e) => setImgSimilarityPct(Number(e.target.value))}
                disabled={isScanning}
                style={{ width: '96px' }}
              />
              <span className="tabular text-secondary" style={{ minWidth: '34px' }}>
                {imgSimilarityPct}%
              </span>
            </label>

            <label className="dsm-check-label">
              <input
                type="checkbox"
                checked={flagCorruptJpeg}
                onChange={(e) => setFlagCorruptJpeg(e.target.checked)}
                disabled={isScanning}
              />
              <span>Flag corrupt JPEGs</span>
            </label>
          </>
        )}

        {mode === 'video' && (
          <>
            <label className="keep-rule-field">
              <span className="tb-label">Duration tol %</span>
              <input
                type="number"
                className="dsm-input tabular"
                aria-label="Duration tolerance percentage"
                min={0}
                max={50}
                step={1}
                value={vidDurationTolPct}
                onChange={(e) =>
                  setVidDurationTolPct(Math.min(50, Math.max(0, Number(e.target.value) || 0)))
                }
                disabled={isScanning}
                style={{ width: '68px' }}
              />
            </label>

            <label className="dsm-check-label">
              <input
                type="checkbox"
                checked={vidCutEnds}
                onChange={(e) => setVidCutEnds(e.target.checked)}
                disabled={isScanning}
              />
              <span>Trim ends (5%)</span>
            </label>

            <label className="dsm-check-label">
              <input
                type="checkbox"
                checked={vidPartialClips}
                onChange={(e) => setVidPartialClips(e.target.checked)}
                disabled={isScanning}
              />
              <span>Partial audio clips</span>
            </label>

            {vidPartialClips && (
              <>
                <label className="keep-rule-field">
                  <span className="tb-label">Min clip %</span>
                  <input
                    type="number"
                    className="dsm-input tabular"
                    aria-label="Minimum clip ratio percentage"
                    min={1}
                    max={100}
                    step={1}
                    value={vidMinClipRatioInput}
                    onChange={(e) => setVidMinClipRatioInput(e.target.value)}
                    onBlur={() =>
                      setVidMinClipRatioInput(
                        String(parseClampedInt(vidMinClipRatioInput, 10, 1, 100)),
                      )
                    }
                    disabled={isScanning}
                    style={{ width: '68px' }}
                  />
                </label>

                <label className="keep-rule-field">
                  <span className="tb-label">Audio sim %</span>
                  <input
                    type="number"
                    className="dsm-input tabular"
                    aria-label="Minimum audio similarity percentage"
                    min={50}
                    max={100}
                    step={1}
                    value={vidAudioSimInput}
                    onChange={(e) => setVidAudioSimInput(e.target.value)}
                    onBlur={() =>
                      setVidAudioSimInput(String(parseClampedInt(vidAudioSimInput, 80, 50, 100)))
                    }
                    disabled={isScanning}
                    style={{ width: '68px' }}
                  />
                </label>
              </>
            )}

            <label className="keep-rule-field">
              <span className="tb-label">Accel</span>
              <select
                className="dsm-select"
                aria-label="Hardware acceleration"
                value={vidHwAccel}
                onChange={(e) => setVidHwAccel(e.target.value as HwAccelMode)}
                disabled={isScanning}
              >
                {HWACCEL_OPTIONS.map((opt) => (
                  <option key={opt.value} value={opt.value}>
                    {opt.label}
                  </option>
                ))}
              </select>
            </label>

            {mediaCaps && (
              <span
                className={`dsm-badge ${mediaCaps.ffmpeg_available ? 'dsm-badge-positive' : 'dsm-badge-warn'}`}
                title={
                  mediaCaps.ffmpeg_available
                    ? `ffmpeg: ${mediaCaps.ffmpeg_path || 'available'}`
                    : 'ffmpeg binary not found'
                }
              >
                {mediaCaps.ffmpeg_available
                  ? `ffmpeg · ${
                      mediaCaps.vaapi && mediaCaps.qsv
                        ? 'VA-API / QSV'
                        : mediaCaps.vaapi
                          ? 'VA-API'
                          : mediaCaps.qsv
                            ? 'QSV'
                            : 'Software'
                    }`
                  : 'ffmpeg missing'}
              </span>
            )}
          </>
        )}

        {mode === 'archive' && (
          <>
            <label className="keep-rule-field">
              <span className="tb-label">Mode</span>
              <select
                className="dsm-select"
                aria-label="Archive inspection mode"
                value={archMode}
                onChange={(e) => setArchMode(e.target.value as ArchiveMode)}
                disabled={isScanning}
              >
                {ARCHIVE_MODE_OPTIONS.map((opt) => (
                  <option key={opt.value} value={opt.value}>
                    {opt.label}
                  </option>
                ))}
              </select>
            </label>

            <label className="keep-rule-field">
              <span className="tb-label">Depth</span>
              <select
                className="dsm-select"
                aria-label="Nested archive depth"
                value={archNestedDepth}
                onChange={(e) => setArchNestedDepth(Number(e.target.value))}
                disabled={isScanning}
              >
                <option value={0}>0</option>
                <option value={1}>1</option>
                <option value={2}>2</option>
                <option value={3}>3</option>
              </select>
            </label>

            <label className="keep-rule-field">
              <span className="tb-label">Max RAM MB</span>
              <input
                type="number"
                className="dsm-input tabular"
                aria-label="Maximum archive RAM in MB"
                min={64}
                max={4096}
                step={64}
                value={archMaxRamInput}
                onChange={(e) => setArchMaxRamInput(e.target.value)}
                onBlur={() =>
                  setArchMaxRamInput(String(parseClampedInt(archMaxRamInput, 256, 64, 4096)))
                }
                disabled={isScanning}
                style={{ width: '82px' }}
              />
            </label>
          </>
        )}

        <label className="dsm-check-label">
          <input
            type="checkbox"
            checked={ignoreEadir}
            onChange={(e) => setIgnoreEadir(e.target.checked)}
            disabled={isScanning}
          />
          <span>Ignore @eaDir</span>
        </label>

        {isScanning ? (
          <button type="button" className="dsm-btn dsm-btn-danger" onClick={handleStop}>
            <Square size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>Stop</span>
          </button>
        ) : (
          <button
            type="button"
            className="dsm-btn dsm-btn-primary"
            onClick={handleRun}
            disabled={videoMissingFfmpeg}
            title={
              videoMissingFfmpeg
                ? 'ffmpeg is required for video duplicate scanning'
                : undefined
            }
          >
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

      {isScanning && (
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
              disabled={ranking || isScanning}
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
              disabled={ranking || isScanning}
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
              disabled={ranking || isScanning}
            />
          </label>

          <button
            type="button"
            className="dsm-btn"
            onClick={handleAutoSelect}
            disabled={ranking || isScanning || report.groups.length === 0}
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

      <div
        className="history-container"
        style={{ paddingBottom: selectedOperations.length > 0 ? '132px' : '24px' }}
      >
        {error && (
          <div className="error-banner" role="alert">
            {error}
          </div>
        )}

        {statusNotice && (
          <div
            className="app-banner app-banner-info"
            style={{ borderRadius: 'var(--radius-md)' }}
            role="status"
          >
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

        {mode === 'video' && mediaCaps && !mediaCaps.ffmpeg_available && (
          <div className="access-callout" style={{ marginTop: 0 }} role="status">
            <div className="access-callout-title">
              <AlertTriangle size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>ffmpeg not detected</span>
            </div>
            <p className="text-secondary" style={{ marginTop: '4px' }}>
              Video duplicate detection requires ffmpeg on PATH or beside the SynDirStat binary.
            </p>
          </div>
        )}

        {report?.warnings && report.warnings.length > 0 && (
          <div className="access-callout" style={{ marginTop: 0 }} role="status">
            <div className="access-callout-title">
              <AlertTriangle size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>Scan notices</span>
            </div>
            <ul className="dedupe-warning-list">
              {report.warnings.map((warn, idx) => (
                <li key={idx}>{warn}</li>
              ))}
            </ul>
          </div>
        )}

        {!report && !isScanning && (
          <div className="panel-box">
            {mode === 'exact' && (
              <>
                <h3>Find exact duplicate files and folders</h3>
                <p className="text-secondary" style={{ maxWidth: '640px' }}>
                  Scans <span className="mono">{scopePath || rootPath}</span> by exact size and{' '}
                  {HASH_OPTIONS.find((h) => h.value === hashAlgo)?.label} hash, rolling up identical
                  subfolders together. No files change until you run remediation.
                </p>
              </>
            )}
            {mode === 'image' && (
              <>
                <h3>Find visually similar images</h3>
                <p className="text-secondary" style={{ maxWidth: '640px' }}>
                  Scans <span className="mono">{scopePath || rootPath}</span> using perceptual image
                  hashes, flags corrupt JPEGs, and lets you compare matches pixel-by-pixel.
                </p>
              </>
            )}
            {mode === 'video' && (
              <>
                <h3>Find similar videos and sub-clips</h3>
                <p className="text-secondary" style={{ maxWidth: '640px' }}>
                  Scans <span className="mono">{scopePath || rootPath}</span> using keyframe 3D-DCT
                  hashes and optional chroma audio alignment for partial clips.
                </p>
              </>
            )}
            {mode === 'archive' && (
              <>
                <h3>Find redundant archives and unpacked copies</h3>
                <p className="text-secondary" style={{ maxWidth: '640px' }}>
                  Inspects <span className="mono">{scopePath || rootPath}</span> archive central
                  headers without full extraction. Inner archive entries stay read-only.
                </p>
              </>
            )}
          </div>
        )}

        {report && (
          <>
            <div className="diff-stats-strip" style={{ marginBottom: 0 }}>
              <div className="diff-stat-item">
                <span>Physical reclaimable</span>
                <strong
                  className={report.physical_reclaimable_bytes > 0 ? 'text-warn' : 'text-positive'}
                >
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
                <span>Examined · Duration</span>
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
                    ? report.files_examined === 0 && (report.warnings?.length ?? 0) > 0
                      ? 'Scan could not examine files. Review the scan notices above.'
                      : 'No duplicates found for the selected scan settings.'
                    : 'No duplicate groups match the current filter.'}
                </p>
              </div>
            ) : (
              <div className="dup-group-list">
                {displayedGroups.map((group) => {
                  const selectedSet = selectedTargets[group.id] || new Set<string>();
                  const unselectedCount = group.items.filter((i) => !selectedSet.has(i.path)).length;
                  const keeper = pickKeeper(group, selectedSet);
                  const badge = groupKindBadge(group.kind);
                  const isImageGroup =
                    group.kind === 'image' || group.mode === 'image' || report.mode === 'image';
                  const isVideoGroup =
                    group.kind === 'video' || group.mode === 'video' || report.mode === 'video';
                  const canCompare = group.items.length >= 2 && (isImageGroup || isVideoGroup);
                  const storyboardItem = isVideoGroup
                    ? (group.items.find((i) => i.is_keeper) ?? keeper ?? group.items[0])
                    : undefined;

                  return (
                    <div key={group.id} className="dup-group-card">
                      <div className="dup-group-head">
                        <div className="dup-group-meta">
                          <span
                            className={`dsm-badge ${group.kind === 'folder' || isImageGroup || isVideoGroup ? 'dsm-badge-accent' : ''}`}
                          >
                            {badge.icon}
                            <span>{badge.label}</span>
                          </span>
                          <strong className="tabular">
                            {isImageGroup || isVideoGroup
                              ? formatBytes(group.size)
                              : `${formatBytes(group.size)} each`}
                          </strong>
                          <span className="text-muted">·</span>
                          <span className="tabular text-secondary">{group.items.length} copies</span>
                          <span className="text-muted">·</span>
                          <span
                            className={`tabular ${
                              group.already_reflinked && group.physical_reclaimable_bytes === 0
                                ? 'text-positive'
                                : 'text-warn'
                            }`}
                          >
                            {formatBytes(group.physical_reclaimable_bytes)} reclaimable
                          </span>
                          {group.similarity_pct !== undefined && (
                            <span className="dsm-badge dsm-badge-accent tabular">
                              {group.similarity_pct.toFixed(1)}% match
                            </span>
                          )}
                          {group.already_reflinked && (
                            <span className="dsm-badge dsm-badge-positive">
                              Shared Btrfs extents
                            </span>
                          )}
                        </div>

                        <div className="dup-group-actions">
                          {canCompare && (
                            <button
                              type="button"
                              className="dsm-btn dsm-btn-sm"
                              onClick={() =>
                                isImageGroup ? setLoupeGroup(group) : setVideoGroup(group)
                              }
                            >
                              <Columns2 size={13} strokeWidth={1.75} aria-hidden="true" />
                              <span>Compare</span>
                            </button>
                          )}
                          <span
                            className="mono text-muted"
                            style={{ fontSize: '11px' }}
                            title={group.hash}
                          >
                            {report.mode && report.mode !== 'exact' ? report.mode : report.hash_algo}:
                            {group.hash.slice(0, 16)}
                          </span>
                        </div>
                      </div>

                      {isVideoGroup && mediaCaps?.ffmpeg_available !== false && storyboardItem && (
                        <VideoStoryboardStrip
                          path={storyboardItem.path}
                          onClick={canCompare ? () => setVideoGroup(group) : undefined}
                        />
                      )}

                      <div className="dup-file-list">
                        {group.items.map((item) => {
                          const isChecked = selectedSet.has(item.path);
                          const isLastUnselected = !isChecked && unselectedCount <= 1;
                          const protectedItem = isItemProtected(item);
                          const isDisabled = protectedItem || isLastUnselected;
                          const isEffectiveKeeper = !isChecked && keeper?.path === item.path;
                          const durationVal =
                            item.duration_secs ??
                            (item.duration_ms ? item.duration_ms / 1000 : undefined);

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
                                  item.virtual_archive_entry
                                    ? 'Archive entries are read-only and cannot be deleted directly'
                                    : item.locked_keeper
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
                                {item.corrupt && (
                                  <span
                                    className="dsm-badge dsm-badge-danger"
                                    title={item.defect_reason || 'Corrupt file detected'}
                                  >
                                    <AlertTriangle size={11} strokeWidth={1.75} aria-hidden="true" />
                                    <span>Corrupt</span>
                                  </span>
                                )}
                                {item.virtual_archive_entry && (
                                  <span
                                    className="dsm-badge"
                                    title={
                                      item.archive_container
                                        ? `Inside ${item.archive_container}`
                                        : 'Read-only archive entry'
                                    }
                                  >
                                    <Archive size={11} strokeWidth={1.75} aria-hidden="true" />
                                    <span>Archive entry</span>
                                  </span>
                                )}
                                {item.locked_keeper && !item.virtual_archive_entry && (
                                  <span className="dsm-badge dsm-badge-accent">
                                    <Shield size={11} strokeWidth={1.75} aria-hidden="true" />
                                    <span>Protected</span>
                                  </span>
                                )}
                                {!isChecked && (item.is_keeper || isEffectiveKeeper) && (
                                  <span className="dsm-badge dsm-badge-positive">Keep</span>
                                )}
                                {item.similarity_pct !== undefined && (
                                  <span className="dsm-badge tabular">
                                    {item.similarity_pct.toFixed(1)}%
                                  </span>
                                )}
                                {item.width && item.height ? (
                                  <span className="dsm-badge tabular">
                                    {item.width}×{item.height}
                                  </span>
                                ) : null}
                                {item.lossless && (
                                  <span className="dsm-badge dsm-badge-positive">Lossless</span>
                                )}
                                {(item.codec || durationVal !== undefined) && (
                                  <span className="dsm-badge tabular">
                                    {[
                                      item.codec,
                                      durationVal !== undefined ? formatMmSs(durationVal) : null,
                                    ]
                                      .filter(Boolean)
                                      .join(' · ')}
                                  </span>
                                )}
                                {item.clip_offset_secs !== undefined && item.clip_offset_secs > 0 && (
                                  <span className="dsm-badge dsm-badge-accent tabular">
                                    Offset {formatMmSs(item.clip_offset_secs)}
                                  </span>
                                )}
                                {item.in_recycle && (
                                  <span className="dsm-badge dsm-badge-warn">#recycle</span>
                                )}
                                {item.shared_extents && !group.already_reflinked && (
                                  <span className="dsm-badge">Shared extents</span>
                                )}
                              </div>

                              {(isImageGroup || isVideoGroup || group.kind === 'archive_entry') && (
                                <span
                                  className="tabular text-secondary"
                                  style={{ fontSize: '12px', flexShrink: 0 }}
                                >
                                  {formatBytes(item.size)}
                                </span>
                              )}

                              <span
                                className="tabular text-muted"
                                style={{ fontSize: '12px', flexShrink: 0 }}
                              >
                                {item.mtime ? DATE_FORMATTER.format(item.mtime * 1000) : '—'}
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
                {visibleGroups.length > visibleLimit && (
                  <div style={{ display: 'flex', justifyContent: 'center', paddingTop: '4px' }}>
                    <button
                      type="button"
                      className="dsm-btn"
                      onClick={() => setVisibleLimit((n) => n + PAGE_SIZE)}
                    >
                      Show {Math.min(PAGE_SIZE, visibleGroups.length - visibleLimit)} more (
                      {(visibleGroups.length - visibleLimit).toLocaleString()} remaining)
                    </button>
                  </div>
                )}
              </div>
            )}
          </>
        )}
      </div>

      <RemediationDrawer
        operations={selectedOperations}
        scanRoot={report?.root_path || rootPath || ''}
        onClearSelection={() => setSelectedTargetsForMode(mode, {})}
        onExecuted={handleRemediationExecuted}
      />

      <ImageDiffLoupe group={loupeGroup} onClose={() => setLoupeGroup(null)} />
      <DualVideoReviewer group={videoGroup} onClose={() => setVideoGroup(null)} />

      <dialog
        ref={auditDialogRef}
        aria-labelledby="audit-log-title"
        className="dsm-dialog"
        onMouseDown={(e) => {
          auditBackdropDownRef.current = e.target === auditDialogRef.current;
        }}
        onClick={(e) => {
          if (auditBackdropDownRef.current && e.target === auditDialogRef.current) {
            auditDialogRef.current?.close();
          }
          auditBackdropDownRef.current = false;
        }}
      >
        <div className="dsm-dialog-head">
          <h1 id="audit-log-title" className="dsm-dialog-title">
            Audit log
          </h1>
          <form method="dialog">
            <button ref={auditCloseBtnRef} type="submit" className="dsm-btn dsm-btn-sm" autoFocus>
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
                        {DATE_TIME_FORMATTER.format(new Date(entry.created_at))}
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
