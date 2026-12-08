import React, { useState, useEffect, useCallback, useRef } from 'react';
import { X } from 'lucide-react';
import { AppSettings, ViewTab, VolumeInfo, ScanSnapshot, ScanProgress } from './types';
import {
  AUTH_REQUIRED_EVENT,
  fetchAuthStatus,
  fetchVolumes,
  fetchSettings,
  saveSettings,
  startScan,
  cancelScan,
  fetchHistory,
  fetchLatestSnapshot,
  fetchSnapshotById,
  subscribeScanEvents,
} from './api/client';
import { Navigation } from './components/Navigation';
import { Overview } from './components/Overview';
import { TreemapView } from './components/TreemapView';
import { DirectoryTree } from './components/DirectoryTree';
import { FileList } from './components/FileList';
import { DuplicatesView } from './components/DuplicatesView';
import { FileTypes } from './components/FileTypes';
import { HistoryView } from './components/HistoryView';
import { SettingsView } from './components/SettingsView';
import { LoginScreen } from './components/LoginScreen';

const DEFAULT_SETTINGS: AppSettings = {
  retention_days: 30,
  max_snapshots: 25,
  theme: 'dark',
  treemap_shading: 'cushion',
  treemap_color_by: 'extension',
  min_rect_size: 4,
  skip_snapshots: true,
  one_filesystem: true,
  scan_dsm_internals: false,
  stale_access_days: 365,
  exclude_patterns: [],
  alerts: {
    webhook_url: '',
    volume_percent_threshold: 0,
    growth_gb_threshold: 0,
  },
};

const TAB_ORDER: ViewTab[] = ['overview', 'treemap', 'directories', 'files', 'duplicates', 'filetypes', 'history', 'settings'];

const IDLE_PROGRESS: ScanProgress = {
  active: false,
  current_path: '',
  scanned_files: 0,
  scanned_dirs: 0,
  scanned_bytes: 0,
  elapsed_seconds: 0,
  scan_rate: 0,
  has_result: false,
};

type AuthState = 'checking' | 'locked' | 'ready';

export const App: React.FC = () => {
  const [authState, setAuthState] = useState<AuthState>('checking');
  const [authEnabled, setAuthEnabled] = useState(false);
  const [sessionKey, setSessionKey] = useState(0);

  const [currentTab, setCurrentTab] = useState<ViewTab>('overview');
  const [volumes, setVolumes] = useState<VolumeInfo[]>([]);
  const [selectedPath, setSelectedPath] = useState<string>('');
  const [snapshot, setSnapshot] = useState<ScanSnapshot | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  // Cross-tab navigation handoffs
  const [treemapFocusPath, setTreemapFocusPath] = useState<string | null>(null);
  const [dirFilter, setDirFilter] = useState<string | undefined>(undefined);
  const [fileExtFilter, setFileExtFilter] = useState<string | undefined>(undefined);
  const [dedupeScopePath, setDedupeScopePath] = useState<string | undefined>(undefined);

  const [settings, setSettings] = useState<AppSettings>(() => ({
    ...DEFAULT_SETTINGS,
    theme: localStorage.getItem('syndirstat_theme') === 'light' ? 'light' : 'dark',
  }));
  const settingsRef = useRef(settings);

  const [progress, setProgress] = useState<ScanProgress>(IDLE_PROGRESS);
  const wasActiveRef = useRef(false);
  const loadedSnapshotIdRef = useRef<string | undefined>(undefined);

  useEffect(() => {
    document.documentElement.setAttribute('data-theme', settings.theme);
    localStorage.setItem('syndirstat_theme', settings.theme);
  }, [settings.theme]);

  // Access lock: check once, and re-lock whenever any request reports auth_required.
  useEffect(() => {
    fetchAuthStatus().then((st) => {
      setAuthEnabled(st.enabled);
      setAuthState(st.enabled && !st.authenticated ? 'locked' : 'ready');
    });
    const onAuthRequired = () => {
      setAuthEnabled(true);
      setAuthState('locked');
    };
    window.addEventListener(AUTH_REQUIRED_EVENT, onAuthRequired);
    return () => window.removeEventListener(AUTH_REQUIRED_EVENT, onAuthRequired);
  }, []);

  // Global keyboard shortcuts: 1-8 switch tabs, / focuses the current view's filter input
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (document.querySelector('dialog[open]')) return;
      if (e.metaKey || e.ctrlKey || e.altKey || e.isComposing || e.keyCode === 229) return;
      const tag = document.activeElement?.tagName;
      if (tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA') return;
      if (e.key === '/') {
        const searchEl = document.querySelector<HTMLInputElement>('[data-view-search]');
        if (searchEl) {
          e.preventDefault();
          setTimeout(() => {
            searchEl.focus();
            searchEl.select();
          }, 0);
        }
        return;
      }
      const num = parseInt(e.key, 10);
      if (num >= 1 && num <= TAB_ORDER.length) {
        setCurrentTab(TAB_ORDER[num - 1]);
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, []);

  const refreshVolumes = useCallback(() => {
    fetchVolumes()
      .then(setVolumes)
      .catch(() => {});
  }, []);

  // Data bootstrap and live scan events; restarts after a successful sign-in.
  useEffect(() => {
    if (authState !== 'ready') return;
    let mounted = true;

    const init = async () => {
      try {
        const [vols, serverSettings] = await Promise.all([
          fetchVolumes(),
          fetchSettings().catch(() => settingsRef.current),
        ]);
        if (!mounted) return;
        setVolumes(vols);
        settingsRef.current = serverSettings;
        setSettings(serverSettings);
        setSelectedPath((prev) => prev || vols[0]?.mount_path || '');

        const recent = await fetchHistory(1).catch(() => []);
        if (mounted && recent.length > 0) {
          try {
            const latest = await fetchLatestSnapshot();
            if (mounted) {
              loadedSnapshotIdRef.current = latest.id;
              setSnapshot(latest);
            }
          } catch {
            // No previous snapshot yet
          }
        }
      } catch (err: unknown) {
        if (mounted) setErrorMsg(err instanceof Error ? err.message : 'Initialization failed');
      }
    };
    init();

    const unsub = subscribeScanEvents((p) => {
      setProgress(p);
      if (p.active) {
        wasActiveRef.current = true;
        return;
      }
      if (p.error) setErrorMsg(p.error);
      const isNewCompletion =
        p.has_result && (wasActiveRef.current || (p.snapshot_id && p.snapshot_id !== loadedSnapshotIdRef.current));
      const finishedScan = wasActiveRef.current;
      wasActiveRef.current = false;
      if (finishedScan) refreshVolumes();
      if (isNewCompletion) {
        fetchLatestSnapshot()
          .then((snap) => {
            loadedSnapshotIdRef.current = snap.id;
            setTreemapFocusPath(null);
            setSnapshot(snap);
          })
          .catch((err: unknown) => setErrorMsg(err instanceof Error ? err.message : 'Failed loading scan result'));
      }
    });

    return () => {
      mounted = false;
      unsub();
    };
  }, [authState, sessionKey, refreshVolumes]);

  const runScan = useCallback(async (path: string) => {
    if (!path.trim()) return;
    setErrorMsg(null);
    try {
      await startScan(path, {
        skip_snapshots: settingsRef.current.skip_snapshots,
        one_filesystem: settingsRef.current.one_filesystem,
      });
    } catch (err: unknown) {
      setErrorMsg(err instanceof Error ? err.message : 'Failed to start scan');
    }
  }, []);

  const handleScanPath = useCallback(
    (path: string) => {
      setSelectedPath(path);
      runScan(path);
    },
    [runScan],
  );

  const handleCancelScan = async () => {
    try {
      await cancelScan();
    } catch (err: unknown) {
      setErrorMsg(err instanceof Error ? err.message : 'Failed to stop scan');
    }
  };

  const handleLoadSnapshot = useCallback(async (id: string) => {
    setErrorMsg(null);
    try {
      const snap = await fetchSnapshotById(id);
      loadedSnapshotIdRef.current = snap.id;
      setTreemapFocusPath(null);
      setSnapshot(snap);
      setCurrentTab('treemap');
    } catch (err: unknown) {
      setErrorMsg(err instanceof Error ? err.message : 'Failed to load snapshot');
    }
  }, []);

  // Side effects stay out of the state updater (it may run twice); the ref keeps rapid
  // successive patches from overwriting each other.
  const handleUpdateSettings = useCallback((patch: Partial<AppSettings>) => {
    const next = { ...settingsRef.current, ...patch };
    settingsRef.current = next;
    setSettings(next);
    saveSettings(next).catch((err: unknown) =>
      setErrorMsg(err instanceof Error ? `Settings not saved: ${err.message}` : 'Settings not saved'),
    );
  }, []);

  const handleInspectExtension = useCallback((ext: string) => {
    setFileExtFilter(ext);
    setCurrentTab('files');
  }, []);

  const handleInspectDirectoriesFilter = useCallback((filter: string) => {
    setDirFilter(filter);
    setCurrentTab('directories');
  }, []);

  const handleOpenInTreemap = useCallback((path: string) => {
    setTreemapFocusPath(path);
    setCurrentTab('treemap');
  }, []);

  const handleFindDuplicatesAt = useCallback((path: string) => {
    setDedupeScopePath(path);
    setCurrentTab('duplicates');
  }, []);

  const handleSignedIn = useCallback(() => {
    setAuthState('ready');
    setSessionKey((k) => k + 1);
  }, []);

  const handleSignedOut = useCallback(() => {
    setSnapshot(null);
    setVolumes([]);
    setAuthState('locked');
  }, []);

  if (authState === 'checking') {
    return <div className="dsm-app" />;
  }
  if (authState === 'locked') {
    return <LoginScreen onSuccess={handleSignedIn} />;
  }

  return (
    <div className="dsm-app">
      <Navigation
        currentTab={currentTab}
        onTabChange={setCurrentTab}
        volumes={volumes}
        selectedPath={selectedPath}
        onPathChange={setSelectedPath}
        onStartScan={() => runScan(selectedPath)}
        onCancelScan={handleCancelScan}
        progress={progress}
        theme={settings.theme}
        onToggleTheme={() => handleUpdateSettings({ theme: settings.theme === 'dark' ? 'light' : 'dark' })}
      />

      {errorMsg && (
        <div className="app-banner app-banner-error" role="alert">
          <span>{errorMsg}</span>
          <button type="button" className="dsm-btn dsm-btn-sm" onClick={() => setErrorMsg(null)} aria-label="Dismiss error">
            <X size={14} strokeWidth={1.5} />
          </button>
        </div>
      )}

      <main className="app-main-content">
        {currentTab === 'overview' && (
          <Overview
            snapshot={snapshot}
            volumes={volumes}
            selectedPath={selectedPath}
            onNavigateTab={setCurrentTab}
            onInspectExtension={handleInspectExtension}
            onInspectDirectoriesFilter={handleInspectDirectoriesFilter}
            onScanPath={handleScanPath}
            scanActive={progress.active}
          />
        )}

        {currentTab === 'treemap' && (
          <TreemapView
            rootNode={snapshot?.root || null}
            focusPath={treemapFocusPath}
            shadingMode={settings.treemap_shading}
            colorBy={settings.treemap_color_by}
            minRectSize={settings.min_rect_size}
            onShadingChange={(mode) => handleUpdateSettings({ treemap_shading: mode })}
            onColorByChange={(mode) => handleUpdateSettings({ treemap_color_by: mode })}
            onFindDuplicates={handleFindDuplicatesAt}
          />
        )}

        {currentTab === 'directories' && (
          <DirectoryTree rootNode={snapshot?.root || null} initialFilter={dirFilter} onOpenInTreemap={handleOpenInTreemap} />
        )}

        {currentTab === 'files' && <FileList rootNode={snapshot?.root || null} initialExt={fileExtFilter} />}

        {currentTab === 'duplicates' && (
          <DuplicatesView
            snapshotId={snapshot?.id}
            rootPath={snapshot?.root_path}
            scopePath={dedupeScopePath}
            onClearScope={() => setDedupeScopePath(undefined)}
          />
        )}

        {currentTab === 'filetypes' && (
          <FileTypes extensions={snapshot?.extensions || []} onSelectExtension={handleInspectExtension} />
        )}

        {currentTab === 'history' && (
          <HistoryView onLoadSnapshot={handleLoadSnapshot} latestSnapshotId={snapshot?.id} defaultPath={selectedPath} />
        )}

        {currentTab === 'settings' && (
          <SettingsView
            settings={settings}
            onUpdateSettings={handleUpdateSettings}
            authEnabled={authEnabled}
            onAuthChanged={setAuthEnabled}
            onSignedOut={handleSignedOut}
          />
        )}
      </main>
    </div>
  );
};
