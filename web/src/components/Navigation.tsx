import React from 'react';
import {
  LayoutGrid,
  Grid2x2,
  FolderTree,
  FileText,
  Copy,
  Tag,
  History,
  Settings,
  Sun,
  Moon,
  Play,
  Square,
  type LucideIcon,
} from 'lucide-react';
import { ViewTab, VolumeInfo, ScanProgress } from '../types';
import { findMatchingVolume, formatBytes, formatDuration } from '../api/client';

interface NavigationProps {
  currentTab: ViewTab;
  onTabChange: (tab: ViewTab) => void;
  volumes: VolumeInfo[];
  selectedPath: string;
  onPathChange: (path: string) => void;
  onStartScan: () => void;
  onCancelScan: () => void;
  progress: ScanProgress;
  theme: 'dark' | 'light';
  onToggleTheme: () => void;
}

export const Navigation: React.FC<NavigationProps> = ({
  currentTab,
  onTabChange,
  volumes,
  selectedPath,
  onPathChange,
  onStartScan,
  onCancelScan,
  progress,
  theme,
  onToggleTheme,
}) => {
  const activeVol = findMatchingVolume(volumes, selectedPath);
  const allOptions = volumes.flatMap((v) => [
    v.mount_path,
    ...(v.shares ? v.shares.map((s) => s.path) : []),
  ]);
  const selectValue = allOptions.includes(selectedPath)
    ? selectedPath
    : activeVol?.mount_path || '';

  const tabs: { id: ViewTab; label: string; Icon: LucideIcon }[] = [
    { id: 'overview', label: 'Overview', Icon: LayoutGrid },
    { id: 'treemap', label: 'Treemap', Icon: Grid2x2 },
    { id: 'directories', label: 'Directories', Icon: FolderTree },
    { id: 'files', label: 'Files', Icon: FileText },
    { id: 'duplicates', label: 'Duplicates', Icon: Copy },
    { id: 'filetypes', label: 'File types', Icon: Tag },
    { id: 'history', label: 'History', Icon: History },
    { id: 'settings', label: 'Settings', Icon: Settings },
  ];

  // Progress estimate from the previous scan of this path (or volume usage at a mount root).
  // Byte rate drives the ETA; it is shown only once it has settled for a few seconds.
  const estimate = (() => {
    const total = progress.estimated_bytes || 0;
    if (!progress.active || total <= 0) return null;
    const pct = Math.min(99, (progress.scanned_bytes / total) * 100);
    let eta: string | null = null;
    if (progress.elapsed_seconds >= 3 && progress.scanned_bytes > 0 && progress.scanned_bytes < total) {
      const rate = progress.scanned_bytes / progress.elapsed_seconds;
      eta = formatDuration((total - progress.scanned_bytes) / rate);
    }
    return { pct, eta };
  })();

  const handleKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === 'Enter') {
      if (e.nativeEvent.isComposing || e.keyCode === 229) return;
      e.preventDefault();
      if (!progress.active && selectedPath.trim()) {
        onStartScan();
      }
    }
  };

  return (
    <header className="app-header">
      <div className="dsm-bar">
        <div className="dsm-brand">
          <svg
            className="dsm-brand-mark"
            viewBox="0 0 20 20"
            fill="none"
            aria-hidden="true"
          >
            <rect x="1" y="1" width="10" height="11" rx="2" fill="currentColor" opacity="0.9" />
            <rect x="13" y="1" width="6" height="6" rx="1.5" fill="var(--accent)" />
            <rect x="13" y="9" width="6" height="10" rx="1.5" fill="currentColor" opacity="0.45" />
            <rect x="1" y="14" width="10" height="5" rx="1.5" fill="currentColor" opacity="0.25" />
          </svg>
          <span>SynDirStat</span>
        </div>

        {activeVol && activeVol.total_bytes > 0 && (
          <div className="vol-capacity-box" title={`${activeVol.mount_path} (${activeVol.filesystem_type})`}>
            <div className="vol-cap-label">
              <span>{activeVol.name}</span>
              <span className="tabular mono">
                {formatBytes(activeVol.used_bytes)} / {formatBytes(activeVol.total_bytes)} ({activeVol.percent_used.toFixed(1)}%)
              </span>
            </div>
            <div className="vol-cap-track">
              <div
                className={`vol-cap-fill ${
                  activeVol.percent_used > 90 ? 'danger' : activeVol.percent_used > 75 ? 'warn' : ''
                }`}
                style={{ width: `${Math.min(100, activeVol.percent_used)}%` }}
              />
            </div>
          </div>
        )}

        <div className="header-actions">
          <button
            type="button"
            className="dsm-btn dsm-btn-sm"
            onClick={onToggleTheme}
            aria-label="Toggle color theme"
          >
            {theme === 'dark' ? <Sun size={16} strokeWidth={1.5} /> : <Moon size={16} strokeWidth={1.5} />}
            <span>{theme === 'dark' ? 'Light' : 'Dark'}</span>
          </button>
        </div>
      </div>

      <div className="app-toolbar">
        <div className="toolbar-scan-group">
          <label htmlFor="volume-select" className="tb-label">Target</label>
          <select
            id="volume-select"
            className="dsm-select"
            value={selectValue}
            onChange={(e) => onPathChange(e.target.value)}
          >
            {volumes.map((v) => (
              <React.Fragment key={v.mount_path}>
                <option value={v.mount_path}>
                  {v.name} ({v.mount_path}){v.filesystem_type && v.filesystem_type !== 'unknown' ? ` · ${v.filesystem_type}` : ''}
                </option>
                {v.shares && v.shares.map((s) => (
                  <option key={s.path} value={s.path}>
                    {'  '}{s.name}
                  </option>
                ))}
              </React.Fragment>
            ))}
          </select>

          <input
            type="text"
            className="dsm-input path-input"
            value={selectedPath}
            onChange={(e) => onPathChange(e.target.value)}
            onKeyDown={handleKeyDown}
            placeholder="/volume1"
            aria-label="Target directory path"
          />

          <button
            type="button"
            className="dsm-btn dsm-btn-primary"
            onClick={onStartScan}
            disabled={progress.active || !selectedPath.trim()}
          >
            <Play size={14} strokeWidth={1.75} />
            <span>Scan</span>
          </button>

          {progress.active && (
            <button
              type="button"
              className="dsm-btn dsm-btn-danger"
              onClick={onCancelScan}
            >
              <Square size={14} strokeWidth={1.75} />
              <span>Stop</span>
            </button>
          )}
        </div>

        <nav className="tab-nav" aria-label="Views">
          {tabs.map(({ id, label, Icon }) => (
            <button
              key={id}
              type="button"
              className={`tab-btn ${currentTab === id ? 'active' : ''}`}
              aria-current={currentTab === id ? 'page' : undefined}
              onClick={() => onTabChange(id)}
            >
              <Icon size={16} strokeWidth={1.5} />
              <span>{label}</span>
            </button>
          ))}
        </nav>
      </div>

      {progress.active && (
        <div className="scan-progress" role="status" aria-live="polite">
          <div className="scan-progress-strip">
            <div className="scan-progress-meta tabular">
              <span className="live-dot" aria-hidden="true" />
              {estimate ? (
                <span>
                  <strong>{estimate.pct.toFixed(0)}%</strong>
                  {estimate.eta ? <span className="text-muted"> · about {estimate.eta} left</span> : null}
                </span>
              ) : null}
              <span>Files: <strong>{progress.scanned_files.toLocaleString()}</strong></span>
              <span>Size: <strong>{formatBytes(progress.scanned_bytes)}</strong></span>
              <span>Rate: <strong>{progress.scan_rate.toLocaleString()}/s</strong></span>
              <span>Elapsed: <strong>{formatDuration(progress.elapsed_seconds)}</strong></span>
            </div>
            <div className="scan-progress-path" title={progress.current_path}>
              {progress.current_path}
            </div>
          </div>
          {estimate && (
            <div className="scan-progress-track" aria-hidden="true">
              <div className="scan-progress-fill" style={{ transform: `scaleX(${estimate.pct / 100})` }} />
            </div>
          )}
        </div>
      )}
    </header>
  );
};
