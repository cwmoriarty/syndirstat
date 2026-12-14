import React, { useState, useEffect, useCallback, useMemo } from 'react';
import { ArrowRight, CalendarClock, History, Play, Plus, Trash2 } from 'lucide-react';
import { SnapshotSummary, ComparisonResult, ScanSchedule, DedupeMode } from '../types';
import {
  fetchHistory,
  compareSnapshots,
  deleteSnapshot,
  fetchSchedules,
  saveSchedule,
  deleteSchedule,
  runScheduleNow,
  formatBytes,
} from '../api/client';

interface HistoryViewProps {
  onLoadSnapshot: (id: string) => void;
  latestSnapshotId?: string;
  defaultPath?: string;
}

type DiffSection = 'growing' | 'shrinking' | 'created' | 'deleted' | 'modified';

const WEEKDAYS = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];

const DEDUPE_MODE_LABELS: Record<DedupeMode, string> = {
  exact: 'Exact',
  image: 'Images',
  video: 'Videos',
  archive: 'Archives',
};

export const HistoryView: React.FC<HistoryViewProps> = ({
  onLoadSnapshot,
  latestSnapshotId,
  defaultPath,
}) => {
  const [snapshots, setSnapshots] = useState<SnapshotSummary[]>([]);
  const [schedules, setSchedules] = useState<ScanSchedule[]>([]);
  const [baseId, setBaseId] = useState<string>('');
  const [targetId, setTargetId] = useState<string>('');
  const [comparison, setComparison] = useState<ComparisonResult | null>(null);
  const [diffTab, setDiffTab] = useState<DiffSection>('growing');
  const [loading, setLoading] = useState(false);
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [hoveredIdx, setHoveredIdx] = useState<number | null>(null);
  const [trendMode, setTrendMode] = useState<'total' | 'shares'>('total');

  // New schedule form state
  const [schedPath, setSchedPath] = useState(defaultPath || '');
  const [schedFreq, setSchedFreq] = useState<'hourly' | 'daily' | 'weekly'>('daily');
  const [schedTime, setSchedTime] = useState('03:00');
  const [schedWeekday, setSchedWeekday] = useState(0);
  const [schedDedupeMode, setSchedDedupeMode] = useState<'' | DedupeMode>('');
  const [schedAlertGbInput, setSchedAlertGbInput] = useState('0');
  const [schedBusy, setSchedBusy] = useState(false);

  useEffect(() => {
    if (!schedPath && defaultPath) {
      setSchedPath(defaultPath);
    }
  }, [defaultPath, schedPath]);

  const loadData = useCallback(async () => {
    try {
      const [list, scheds] = await Promise.all([
        fetchHistory(100),
        fetchSchedules().catch(() => [] as ScanSchedule[]),
      ]);
      setSnapshots(list);
      setSchedules(scheds);
      if (list.length >= 2) {
        setBaseId((prev) => (prev && list.some((s) => s.id === prev) ? prev : list[1].id));
        setTargetId((prev) => (prev && list.some((s) => s.id === prev) ? prev : list[0].id));
      }
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to load history');
    }
  }, []);

  useEffect(() => {
    loadData();
  }, [loadData, latestSnapshotId]);

  const handleCompare = async () => {
    if (!baseId || !targetId) return;
    setLoading(true);
    setError(null);
    try {
      const res = await compareSnapshots(baseId, targetId);
      setComparison(res);
      setDiffTab('growing');
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Comparison failed');
    } finally {
      setLoading(false);
    }
  };

  const handleDelete = async (id: string) => {
    setError(null);
    try {
      await deleteSnapshot(id);
      setConfirmDeleteId(null);
      if (comparison?.base_snapshot_id === id || comparison?.target_snapshot_id === id) {
        setComparison(null);
      }
      await loadData();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Delete failed');
    }
  };

  const handleAddSchedule = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!schedPath.trim()) return;
    setSchedBusy(true);
    setError(null);
    try {
      const [hh, mm] = schedTime.split(':').map((n) => parseInt(n, 10) || 0);
      const parsedAlertGb = Number(schedAlertGbInput.trim());
      const dedupeAlertGb =
        schedDedupeMode !== '' && Number.isFinite(parsedAlertGb) && parsedAlertGb > 0
          ? parsedAlertGb
          : 0;
      await saveSchedule({
        path: schedPath.trim(),
        frequency: schedFreq,
        hour: hh,
        minute: mm,
        weekday: schedWeekday,
        enabled: true,
        auto_dedupe_mode: schedDedupeMode || null,
        dedupe_alert_gb: dedupeAlertGb,
      });
      await loadData();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to save schedule');
    } finally {
      setSchedBusy(false);
    }
  };

  const handleToggleSchedule = async (s: ScanSchedule) => {
    setError(null);
    try {
      await saveSchedule({ ...s, enabled: !s.enabled });
      await loadData();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to update schedule');
    }
  };

  const handleRunSchedule = async (id: string) => {
    setError(null);
    try {
      await runScheduleNow(id);
      await loadData();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to trigger schedule');
    }
  };

  const handleDeleteSchedule = async (id: string) => {
    setError(null);
    try {
      await deleteSchedule(id);
      await loadData();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to delete schedule');
    }
  };

  // Build chronological trend series for the most recently scanned root path
  const trendData = useMemo(() => {
    if (snapshots.length < 2) return { rootPath: '', points: [] as SnapshotSummary[] };
    const focusRoot = snapshots[0].root_path;
    const pts = snapshots
      .filter((s) => s.root_path === focusRoot)
      .slice(0, 30)
      .reverse();
    return { rootPath: focusRoot, points: pts };
  }, [snapshots]);

  const baseSnap = snapshots.find((s) => s.id === baseId);
  const targetSnap = snapshots.find((s) => s.id === targetId);
  const differentRoots = Boolean(baseSnap && targetSnap && baseSnap.root_path !== targetSnap.root_path);

  const growingDirs = comparison?.growing_directories || [];
  const shrinkingDirs = comparison?.shrinking_directories || [];
  const createdFiles = comparison?.created_files || [];
  const deletedFiles = comparison?.deleted_files || [];
  const modifiedFiles = comparison?.modified_files || [];
  // Exact totals come from the server; lists are capped to the largest changes.
  const counts = {
    growing: comparison?.growing_count ?? growingDirs.length,
    shrinking: comparison?.shrinking_count ?? shrinkingDirs.length,
    created: comparison?.created_count ?? createdFiles.length,
    deleted: comparison?.deleted_count ?? deletedFiles.length,
    modified: comparison?.modified_count ?? modifiedFiles.length,
  };
  const activeList =
    diffTab === 'growing' ? growingDirs : diffTab === 'shrinking' ? shrinkingDirs
      : diffTab === 'created' ? createdFiles : diffTab === 'deleted' ? deletedFiles : modifiedFiles;
  const activeCount = counts[diffTab];

  // SVG Trend Chart Geometry (Total volume or per-folder growth breakdown)
  const SHARE_COLORS = ['var(--accent)', '#4eb5c9', '#d9a441', '#8f7ae6', '#d46b48', '#e85d99'];

  const renderTrendChart = () => {
    const pts = trendData.points;
    if (pts.length < 2) return null;

    // Collect top 6 direct child folders across the trend window (by latest/max size).
    const folderMax = new Map<string, number>();
    for (const p of pts) {
      for (const ch of p.top_children || []) {
        const cur = folderMax.get(ch.name) || 0;
        if (ch.size > cur) folderMax.set(ch.name, ch.size);
      }
    }
    const shareNames = [...folderMax.entries()]
      .sort((a, b) => b[1] - a[1])
      .slice(0, 6)
      .map(([name]) => name);
    const hasShares = shareNames.length > 0;
    const activeMode = trendMode === 'shares' && hasShares ? 'shares' : 'total';

    const W = 800;
    const H = 200;
    const padL = 72;
    const padR = 20;
    const padT = 16;
    const padB = 28;
    const plotW = W - padL - padR;
    const plotH = H - padT - padB;

    const shareSeries = shareNames.map((name, idx) => ({
      name,
      color: SHARE_COLORS[idx % SHARE_COLORS.length],
      values: pts.map((p) => p.top_children?.find((c) => c.name === name)?.size ?? 0),
    }));

    let maxBytes = 1;
    let minBytes = 0;
    if (activeMode === 'shares') {
      const allVals = shareSeries.flatMap((s) => s.values);
      maxBytes = Math.max(1, ...allVals);
      minBytes = 0;
    } else {
      maxBytes = Math.max(1, ...pts.map((p) => Math.max(p.total_bytes, p.total_allocated)));
      minBytes = Math.min(...pts.map((p) => Math.min(p.total_bytes, p.total_allocated)));
    }
    const span = Math.max(maxBytes - minBytes, maxBytes * 0.15, 1);
    const yMin = activeMode === 'shares' ? 0 : Math.max(0, minBytes - span * 0.1);
    const yMax = maxBytes + span * 0.1;

    const xOf = (i: number) => padL + (i / (pts.length - 1)) * plotW;
    const yOf = (val: number) => padT + plotH - ((val - yMin) / (yMax - yMin)) * plotH;

    const logicalLine = pts.map((p, i) => `${i === 0 ? 'M' : 'L'}${xOf(i).toFixed(1)},${yOf(p.total_bytes).toFixed(1)}`).join(' ');
    const allocLine = pts.map((p, i) => `${i === 0 ? 'M' : 'L'}${xOf(i).toFixed(1)},${yOf(p.total_allocated).toFixed(1)}`).join(' ');
    const areaPath = `${logicalLine} L${xOf(pts.length - 1).toFixed(1)},${(padT + plotH).toFixed(1)} L${xOf(0).toFixed(1)},${(padT + plotH).toFixed(1)} Z`;

    const gridTicks = [0, 0.5, 1].map((t) => ({
      y: padT + plotH * (1 - t),
      val: yMin + (yMax - yMin) * t,
    }));

    const activeIdx = hoveredIdx !== null ? hoveredIdx : pts.length - 1;
    const activePt = pts[activeIdx];
    const firstPt = pts[0];
    const netChange = activePt.total_bytes - firstPt.total_bytes;

    return (
      <div className="panel-box">
        <div className="panel-head-row">
          <h3 style={{ margin: 0 }}>
            Storage trend · <span className="mono text-secondary" style={{ fontSize: '13px' }}>{trendData.rootPath}</span>
          </h3>
          {hasShares && (
            <div className="seg-control" role="group" aria-label="Trend view">
              <button
                type="button"
                className={`seg-btn ${activeMode === 'total' ? 'active' : ''}`}
                onClick={() => setTrendMode('total')}
              >
                Total
              </button>
              <button
                type="button"
                className={`seg-btn ${activeMode === 'shares' ? 'active' : ''}`}
                onClick={() => setTrendMode('shares')}
              >
                By folder
              </button>
            </div>
          )}
        </div>
        <div className="trend-chart-wrap">
          <svg
            className="trend-svg"
            viewBox={`0 0 ${W} ${H}`}
            preserveAspectRatio="none"
            onMouseLeave={() => setHoveredIdx(null)}
          >
            {gridTicks.map((gt, idx) => (
              <g key={idx}>
                <line
                  x1={padL}
                  y1={gt.y}
                  x2={W - padR}
                  y2={gt.y}
                  stroke="var(--border-hairline)"
                  strokeWidth="1"
                />
                <text
                  x={padL - 8}
                  y={gt.y + 4}
                  textAnchor="end"
                  fill="var(--text-muted)"
                  fontSize="11"
                  fontFamily="var(--font-mono)"
                >
                  {formatBytes(gt.val)}
                </text>
              </g>
            ))}

            {activeMode === 'total' ? (
              <>
                <path d={areaPath} fill="var(--accent)" opacity="0.1" />
                <path d={allocLine} fill="none" stroke="var(--text-muted)" strokeWidth="1.5" strokeDasharray="4 3" />
                <path d={logicalLine} fill="none" stroke="var(--accent)" strokeWidth="2" />
                {pts.map((p, i) => (
                  <circle
                    key={p.id}
                    cx={xOf(i)}
                    cy={yOf(p.total_bytes)}
                    r={hoveredIdx === i ? 5 : 3}
                    fill="var(--accent)"
                    stroke="var(--bg-surface)"
                    strokeWidth="1.5"
                  />
                ))}
              </>
            ) : (
              shareSeries.map((series) => {
                const pathD = series.values
                  .map((v, i) => `${i === 0 ? 'M' : 'L'}${xOf(i).toFixed(1)},${yOf(v).toFixed(1)}`)
                  .join(' ');
                return (
                  <g key={series.name}>
                    <path d={pathD} fill="none" stroke={series.color} strokeWidth="2" />
                    {series.values.map((v, i) => (
                      <circle
                        key={`${series.name}-${i}`}
                        cx={xOf(i)}
                        cy={yOf(v)}
                        r={hoveredIdx === i ? 4.5 : 2.5}
                        fill={series.color}
                        stroke="var(--bg-surface)"
                        strokeWidth="1.25"
                      />
                    ))}
                  </g>
                );
              })
            )}

            {pts.map((p, i) => (
              <rect
                key={`hit-${p.id}`}
                x={xOf(i) - plotW / (pts.length * 2)}
                y={padT}
                width={plotW / pts.length}
                height={plotH}
                fill="transparent"
                onMouseEnter={() => setHoveredIdx(i)}
              />
            ))}

            <text x={padL} y={H - 6} fill="var(--text-muted)" fontSize="11" fontFamily="var(--font-mono)">
              {new Date(pts[0].created_at).toLocaleDateString()}
            </text>
            <text x={W - padR} y={H - 6} textAnchor="end" fill="var(--text-muted)" fontSize="11" fontFamily="var(--font-mono)">
              {new Date(pts[pts.length - 1].created_at).toLocaleDateString()}
            </text>
          </svg>

          <div className="trend-legend">
            {activeMode === 'total' ? (
              <>
                <div className="trend-legend-keys">
                  <span className="trend-key">
                    <span className="trend-swatch" /> Logical size
                  </span>
                  <span className="trend-key">
                    <span className="trend-swatch trend-swatch-dashed" /> Physical allocated
                  </span>
                </div>
                <div className="tabular mono">
                  {new Date(activePt.created_at).toLocaleString()} · {formatBytes(activePt.total_bytes)}
                  {' '}
                  <span className={netChange > 0 ? 'text-danger' : netChange < 0 ? 'text-positive' : 'text-muted'}>
                    ({netChange >= 0 ? '+' : ''}{formatBytes(netChange)} vs earliest)
                  </span>
                </div>
              </>
            ) : (
              <>
                <div className="trend-legend-keys" style={{ flexWrap: 'wrap' }}>
                  {shareSeries.map((s) => {
                    const cur = s.values[activeIdx] ?? 0;
                    const delta = cur - (s.values[0] ?? 0);
                    return (
                      <span key={s.name} className="trend-key tabular">
                        <span className="color-dot" style={{ backgroundColor: s.color }} />
                        <span className="mono">{s.name}</span>
                        <span className="text-muted">
                          {formatBytes(cur)}
                          {delta !== 0 ? ` (${delta > 0 ? '+' : ''}${formatBytes(delta)})` : ''}
                        </span>
                      </span>
                    );
                  })}
                </div>
                <div className="tabular mono text-muted">
                  {new Date(activePt.created_at).toLocaleString()}
                </div>
              </>
            )}
          </div>
        </div>
      </div>
    );
  };

  return (
    <div className="history-container">
      {renderTrendChart()}

      <div className="panel-box">
        <div style={{ display: 'flex', alignItems: 'center', gap: '8px', marginBottom: '12px' }}>
          <CalendarClock size={16} strokeWidth={1.5} className="text-secondary" />
          <h3 style={{ margin: 0 }}>Scheduled scans</h3>
        </div>
        <p className="text-secondary" style={{ marginBottom: '12px' }}>
          Automate snapshots to build storage history.
        </p>

        <form className="schedule-form" onSubmit={handleAddSchedule}>
          <input
            type="text"
            className="dsm-input mono"
            style={{ flex: 1, minWidth: '220px' }}
            placeholder="/volume1"
            value={schedPath}
            onChange={(e) => setSchedPath(e.target.value)}
            aria-label="Schedule target directory"
          />
          <select
            className="dsm-select"
            value={schedFreq}
            onChange={(e) => setSchedFreq(e.target.value as 'hourly' | 'daily' | 'weekly')}
            aria-label="Schedule frequency"
          >
            <option value="hourly">Hourly</option>
            <option value="daily">Daily</option>
            <option value="weekly">Weekly</option>
          </select>
          {schedFreq === 'weekly' && (
            <select
              className="dsm-select"
              value={schedWeekday}
              onChange={(e) => setSchedWeekday(Number(e.target.value))}
              aria-label="Day of week"
            >
              {WEEKDAYS.map((day, idx) => (
                <option key={day} value={idx}>{day}</option>
              ))}
            </select>
          )}
          <input
            type="time"
            className="dsm-input tabular"
            value={schedTime}
            onChange={(e) => setSchedTime(e.target.value)}
            aria-label="Run time"
          />
          <label className="keep-rule-field">
            <span className="tb-label">Post-scan dedupe</span>
            <select
              className="dsm-select"
              value={schedDedupeMode}
              onChange={(e) => setSchedDedupeMode(e.target.value as '' | DedupeMode)}
              aria-label="Post-scan dedupe mode"
            >
              <option value="">Off</option>
              <option value="exact">Exact</option>
              <option value="image">Images</option>
              <option value="video">Videos</option>
              <option value="archive">Archives</option>
            </select>
          </label>
          {schedDedupeMode !== '' && (
            <label className="keep-rule-field">
              <span className="tb-label">Alert above (GB)</span>
              <input
                type="number"
                className="dsm-input tabular"
                style={{ width: '88px' }}
                min={0}
                step="any"
                placeholder="0"
                value={schedAlertGbInput}
                onChange={(e) => setSchedAlertGbInput(e.target.value)}
                onBlur={() => {
                  const trimmed = schedAlertGbInput.trim();
                  if (trimmed === '') {
                    setSchedAlertGbInput('0');
                    return;
                  }
                  const n = Number(trimmed);
                  setSchedAlertGbInput(Number.isFinite(n) && n >= 0 ? String(n) : '0');
                }}
                aria-label="Dedupe alert threshold in GB"
              />
            </label>
          )}
          <button type="submit" className="dsm-btn dsm-btn-primary" disabled={schedBusy || !schedPath.trim()}>
            <Plus size={14} strokeWidth={1.75} />
            <span>Add schedule</span>
          </button>
        </form>

        {schedules.length > 0 && (
          <div className="table-scroll-wrapper">
            <table className="dsm-table">
              <thead>
                <tr>
                  <th scope="col">Path</th>
                  <th scope="col" style={{ width: '160px' }}>Cadence</th>
                  <th scope="col" style={{ width: '150px' }}>Next run</th>
                  <th scope="col" style={{ width: '130px' }}>Status</th>
                  <th scope="col" style={{ width: '190px' }}>Actions</th>
                </tr>
              </thead>
              <tbody>
                {schedules.map((s) => (
                  <tr key={s.id}>
                    <td className="schedule-path-cell">
                      <div className="mono">{s.path}</div>
                      {(s.auto_dedupe_mode ||
                        s.last_dedupe_reclaimable_bytes != null ||
                        Boolean(s.last_dedupe_note)) && (
                        <div className="schedule-dedupe-meta">
                          {s.auto_dedupe_mode && (
                            <span className="dsm-badge">
                              Dedupe: {DEDUPE_MODE_LABELS[s.auto_dedupe_mode] ?? s.auto_dedupe_mode}
                              {s.dedupe_alert_gb && s.dedupe_alert_gb > 0
                                ? ` · Alert ≥ ${s.dedupe_alert_gb} GB`
                                : ''}
                            </span>
                          )}
                          {s.last_dedupe_reclaimable_bytes != null && (
                            <span
                              className="dsm-badge dsm-badge-accent tabular"
                              title={
                                s.last_dedupe_at
                                  ? `Last dedupe: ${new Date(s.last_dedupe_at).toLocaleString()}`
                                  : undefined
                              }
                            >
                              {`${formatBytes(s.last_dedupe_reclaimable_bytes)} reclaimable · ${s.last_dedupe_groups ?? 0} groups`}
                            </span>
                          )}
                          {s.last_dedupe_note && (
                            <span className="dsm-badge dsm-badge-warn" title={s.last_dedupe_note}>
                              {s.last_dedupe_note}
                            </span>
                          )}
                        </div>
                      )}
                    </td>
                    <td className="tabular">
                      {s.frequency === 'hourly'
                        ? `Hourly at :${String(s.minute).padStart(2, '0')}`
                        : s.frequency === 'weekly'
                          ? `${WEEKDAYS[s.weekday]?.slice(0, 3)} ${String(s.hour).padStart(2, '0')}:${String(s.minute).padStart(2, '0')}`
                          : `Daily ${String(s.hour).padStart(2, '0')}:${String(s.minute).padStart(2, '0')}`}
                    </td>
                    <td className="tabular text-muted">
                      {s.enabled && s.next_run_at ? new Date(s.next_run_at).toLocaleString() : 'Paused'}
                    </td>
                    <td>
                      <span className="status-badge" title={s.last_error || ''}>
                        <span className={`status-dot ${s.last_status || ''}`} />
                        {s.last_status || 'Pending'}
                      </span>
                    </td>
                    <td>
                      <div style={{ display: 'flex', alignItems: 'center', gap: '8px' }}>
                        <button
                          type="button"
                          role="switch"
                          aria-checked={s.enabled}
                          aria-label={`Toggle schedule for ${s.path}`}
                          className="toggle-switch"
                          onClick={() => handleToggleSchedule(s)}
                        >
                          <span className="toggle-thumb" />
                        </button>
                        <button
                          type="button"
                          className="dsm-btn dsm-btn-sm"
                          onClick={() => handleRunSchedule(s.id)}
                          aria-label={`Run schedule for ${s.path} now`}
                          title="Run schedule now"
                        >
                          <Play size={12} strokeWidth={1.75} aria-hidden="true" />
                        </button>
                        <button
                          type="button"
                          className="dsm-btn dsm-btn-sm"
                          onClick={() => handleDeleteSchedule(s.id)}
                          aria-label={`Delete schedule for ${s.path}`}
                          title="Delete schedule"
                        >
                          <Trash2 size={12} strokeWidth={1.5} aria-hidden="true" />
                        </button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>

      <div className="panel-box">
        <h3>Compare snapshots</h3>

        <div className="compare-controls">
          <div className="control-col">
            <label htmlFor="base-snap-select">Base (older)</label>
            <select
              id="base-snap-select"
              className="dsm-select"
              value={baseId}
              onChange={(e) => setBaseId(e.target.value)}
            >
              <option value="">Choose baseline</option>
              {snapshots.map((s) => (
                <option key={s.id} value={s.id}>
                  {new Date(s.created_at).toLocaleString()} · {s.root_path} ({formatBytes(s.total_bytes)})
                </option>
              ))}
            </select>
          </div>

          <div className="control-col">
            <label htmlFor="target-snap-select">Target (newer)</label>
            <select
              id="target-snap-select"
              className="dsm-select"
              value={targetId}
              onChange={(e) => setTargetId(e.target.value)}
            >
              <option value="">Choose target</option>
              {snapshots.map((s) => (
                <option key={s.id} value={s.id}>
                  {new Date(s.created_at).toLocaleString()} · {s.root_path} ({formatBytes(s.total_bytes)})
                </option>
              ))}
            </select>
          </div>

          <button
            type="button"
            className="dsm-btn dsm-btn-primary"
            disabled={!baseId || !targetId || baseId === targetId || loading}
            onClick={handleCompare}
          >
            <span>{loading ? 'Comparing' : 'Compare'}</span>
            <ArrowRight size={14} strokeWidth={1.5} />
          </button>
        </div>

        {differentRoots && (
          <div className="error-banner" style={{ background: 'var(--accent-subtle)', color: 'var(--accent)' }}>
            Selected snapshots have different root paths ({baseSnap?.root_path} vs {targetSnap?.root_path}). Every unmatched file will appear as added or removed.
          </div>
        )}

        {error && <div className="error-banner">{error}</div>}
      </div>

      {comparison && (
        <div className="panel-box">
          <h3>Comparison results</h3>
          <div className="diff-stats-strip">
            <div className="diff-stat-item">
              <span>Net byte delta</span>
              <strong className={comparison.net_bytes_diff > 0 ? 'text-danger' : 'text-positive'}>
                {comparison.net_bytes_diff > 0 ? '+' : ''}
                {formatBytes(comparison.net_bytes_diff)}
              </strong>
            </div>
            <div className="diff-stat-item">
              <span>Net file delta</span>
              <strong>
                {comparison.net_files_diff > 0 ? `+${comparison.net_files_diff.toLocaleString()}` : comparison.net_files_diff.toLocaleString()}
              </strong>
            </div>
            <div className="diff-stat-item">
              <span>Created files</span>
              <strong className="text-accent">{counts.created.toLocaleString()}</strong>
            </div>
            <div className="diff-stat-item">
              <span>Deleted files</span>
              <strong className="text-warn">{counts.deleted.toLocaleString()}</strong>
            </div>
            <div className="diff-stat-item">
              <span>Modified files</span>
              <strong>{counts.modified.toLocaleString()}</strong>
            </div>
          </div>

          <div className="sub-tabs" role="tablist">
            <button
              type="button"
              role="tab"
              aria-selected={diffTab === 'growing'}
              className={`tab-btn ${diffTab === 'growing' ? 'active' : ''}`}
              onClick={() => setDiffTab('growing')}
            >
              Growing dirs ({counts.growing.toLocaleString()})
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={diffTab === 'shrinking'}
              className={`tab-btn ${diffTab === 'shrinking' ? 'active' : ''}`}
              onClick={() => setDiffTab('shrinking')}
            >
              Shrinking dirs ({counts.shrinking.toLocaleString()})
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={diffTab === 'created'}
              className={`tab-btn ${diffTab === 'created' ? 'active' : ''}`}
              onClick={() => setDiffTab('created')}
            >
              Created files ({counts.created.toLocaleString()})
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={diffTab === 'deleted'}
              className={`tab-btn ${diffTab === 'deleted' ? 'active' : ''}`}
              onClick={() => setDiffTab('deleted')}
            >
              Deleted files ({counts.deleted.toLocaleString()})
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={diffTab === 'modified'}
              className={`tab-btn ${diffTab === 'modified' ? 'active' : ''}`}
              onClick={() => setDiffTab('modified')}
            >
              Modified files ({counts.modified.toLocaleString()})
            </button>
          </div>

          {activeCount > activeList.length && (
            <p className="text-muted" style={{ fontSize: '12px', marginBottom: '8px' }}>
              Showing the {activeList.length.toLocaleString()} largest of {activeCount.toLocaleString()} changes
            </p>
          )}

          {(diffTab === 'growing' || diffTab === 'shrinking') && (
            <div className="table-scroll-wrapper" style={{ maxHeight: '320px' }}>
              <table className="dsm-table">
                <thead>
                  <tr>
                    <th scope="col">Directory path</th>
                    <th scope="col" style={{ width: '120px' }} className="num">Base size</th>
                    <th scope="col" style={{ width: '120px' }} className="num">Target size</th>
                    <th scope="col" style={{ width: '120px' }} className="num">Delta</th>
                  </tr>
                </thead>
                <tbody>
                  {(diffTab === 'growing' ? growingDirs : shrinkingDirs).map((d) => (
                    <tr key={d.path}>
                      <td className="mono">{d.path}</td>
                      <td className="num tabular">{formatBytes(d.old_size)}</td>
                      <td className="num tabular">{formatBytes(d.new_size)}</td>
                      <td className={`num tabular ${d.size_diff > 0 ? 'text-danger' : 'text-positive'}`}>
                        {d.size_diff > 0 ? '+' : ''}
                        {formatBytes(d.size_diff)}
                      </td>
                    </tr>
                  ))}
                  {(diffTab === 'growing' ? growingDirs : shrinkingDirs).length === 0 && (
                    <tr>
                      <td colSpan={4} className="text-muted">No directory size changes in this category.</td>
                    </tr>
                  )}
                </tbody>
              </table>
            </div>
          )}

          {(diffTab === 'created' || diffTab === 'deleted' || diffTab === 'modified') && (
            <div className="table-scroll-wrapper" style={{ maxHeight: '320px' }}>
              <table className="dsm-table">
                <thead>
                  <tr>
                    <th scope="col">File name</th>
                    <th scope="col">Path</th>
                    <th scope="col" style={{ width: '96px' }}>Type</th>
                    <th scope="col" style={{ width: '112px' }} className="num">Old size</th>
                    <th scope="col" style={{ width: '112px' }} className="num">New size</th>
                    <th scope="col" style={{ width: '112px' }} className="num">Delta</th>
                  </tr>
                </thead>
                <tbody>
                  {(diffTab === 'created'
                    ? createdFiles
                    : diffTab === 'deleted'
                      ? deletedFiles
                      : modifiedFiles
                  )
                    .map((f) => (
                      <tr key={f.path}>
                        <td>{f.name}</td>
                        <td className="mono text-muted">{f.path}</td>
                        <td className="mono">{f.ext || '—'}</td>
                        <td className="num tabular text-muted">{formatBytes(f.old_size)}</td>
                        <td className="num tabular">{formatBytes(f.new_size)}</td>
                        <td className={`num tabular ${f.size_diff > 0 ? 'text-danger' : f.size_diff < 0 ? 'text-positive' : 'text-muted'}`}>
                          {f.size_diff > 0 ? '+' : ''}
                          {formatBytes(f.size_diff)}
                        </td>
                      </tr>
                    ))}
                  {(diffTab === 'created'
                    ? createdFiles
                    : diffTab === 'deleted'
                      ? deletedFiles
                      : modifiedFiles
                  ).length === 0 && (
                    <tr>
                      <td colSpan={6} className="text-muted">No files in this category.</td>
                    </tr>
                  )}
                </tbody>
              </table>
            </div>
          )}
        </div>
      )}

      <div className="panel-box">
        <h3>Saved snapshots</h3>
        {snapshots.length === 0 ? (
          <div className="empty-state" style={{ minHeight: '140px' }}>
            <History size={24} strokeWidth={1.5} />
            <div className="empty-state-desc">No persisted snapshots yet. Run a scan to record history.</div>
          </div>
        ) : (
          <div tabIndex={0} role="region" aria-label="Historical snapshots" className="table-scroll-wrapper">
            <table className="dsm-table">
              <thead>
                <tr>
                  <th scope="col">Captured</th>
                  <th scope="col">Root path</th>
                  <th scope="col" style={{ width: '104px' }} className="num">Logical</th>
                  <th scope="col" style={{ width: '104px' }} className="num">Allocated</th>
                  <th scope="col" style={{ width: '88px' }} className="num">Files</th>
                  <th scope="col" style={{ width: '80px' }} className="num">Duration</th>
                  <th scope="col" style={{ width: '180px' }}>Actions</th>
                </tr>
              </thead>
              <tbody>
                {snapshots.map((s) => (
                  <tr key={s.id}>
                    <td className="tabular">{new Date(s.created_at).toLocaleString()}</td>
                    <td className="mono">{s.root_path}</td>
                    <td className="num tabular">{formatBytes(s.total_bytes)}</td>
                    <td className="num tabular text-muted">{formatBytes(s.total_allocated)}</td>
                    <td className="num tabular">{s.total_files.toLocaleString()}</td>
                    <td className="num tabular">{s.duration_secs.toFixed(1)}s</td>
                    <td>
                      <div style={{ display: 'flex', gap: '6px' }}>
                        <button
                          type="button"
                          className="dsm-btn dsm-btn-sm"
                          onClick={() => onLoadSnapshot(s.id)}
                        >
                          Load
                        </button>
                        {confirmDeleteId === s.id ? (
                          <>
                            <button
                              type="button"
                              className="dsm-btn dsm-btn-sm dsm-btn-danger"
                              onClick={() => handleDelete(s.id)}
                            >
                              Confirm
                            </button>
                            <button
                              type="button"
                              className="dsm-btn dsm-btn-sm"
                              onClick={() => setConfirmDeleteId(null)}
                            >
                              Cancel
                            </button>
                          </>
                        ) : (
                          <button
                            type="button"
                            className="dsm-btn dsm-btn-sm"
                            onClick={() => setConfirmDeleteId(s.id)}
                            aria-label={`Delete snapshot from ${new Date(s.created_at).toLocaleString()}`}
                          >
                            <Trash2 size={13} strokeWidth={1.5} />
                            <span>Delete</span>
                          </button>
                        )}
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>
    </div>
  );
};
