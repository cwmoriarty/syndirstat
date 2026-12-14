import React, { useState, useEffect } from 'react';
import { Bell, Check, Copy, Moon, Plus, Send, Sun, Trash2, X } from 'lucide-react';
import { AppSettings, TreemapColorBy } from '../types';
import { pruneHistory, sendTestAlert } from '../api/client';
import { AccessPanel } from './AccessPanel';

interface SettingsViewProps {
  settings: AppSettings;
  onUpdateSettings: (patch: Partial<AppSettings>) => void;
  authEnabled: boolean;
  onAuthChanged: (enabled: boolean) => void;
  onSignedOut: () => void;
}

const EXCLUDE_PRESETS = ['node_modules', '.git', '*.sparsebundle', 'Transcode', '@Recycle'];

export const SettingsView: React.FC<SettingsViewProps> = ({
  settings,
  onUpdateSettings,
  authEnabled,
  onAuthChanged,
  onSignedOut,
}) => {
  const [pruneResult, setPruneResult] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);

  // Path exclusions
  const [newPattern, setNewPattern] = useState('');
  const excludes = settings.exclude_patterns || [];
  const staleAccessDays = settings.stale_access_days ?? 365;

  // Threshold alerts
  const [webhookUrl, setWebhookUrl] = useState(settings.alerts?.webhook_url || '');
  const [volThreshold, setVolThreshold] = useState(settings.alerts?.volume_percent_threshold || 0);
  const [growthThreshold, setGrowthThreshold] = useState(settings.alerts?.growth_gb_threshold || 0);
  const [alertStatus, setAlertStatus] = useState<{ kind: 'ok' | 'error'; text: string } | null>(null);
  const [testingAlert, setTestingAlert] = useState(false);

  useEffect(() => {
    setWebhookUrl(settings.alerts?.webhook_url || '');
    setVolThreshold(settings.alerts?.volume_percent_threshold || 0);
    setGrowthThreshold(settings.alerts?.growth_gb_threshold || 0);
  }, [settings.alerts?.webhook_url, settings.alerts?.volume_percent_threshold, settings.alerts?.growth_gb_threshold]);

  const handlePrune = async () => {
    try {
      const deleted = await pruneHistory(settings.retention_days, settings.max_snapshots);
      setPruneResult(`Removed ${deleted} old ${deleted === 1 ? 'snapshot' : 'snapshots'}`);
    } catch (err: unknown) {
      setPruneResult(err instanceof Error ? err.message : 'Prune failed');
    }
  };

  const handleCopyRepo = () => {
    navigator.clipboard?.writeText('https://cpan.zip').then(() => {
      setCopied(true);
      setTimeout(() => setCopied(false), 1800);
    });
  };

  const addExclude = (raw: string) => {
    const clean = raw.trim();
    if (!clean || excludes.includes(clean)) return;
    onUpdateSettings({ exclude_patterns: [...excludes, clean] });
    setNewPattern('');
  };

  const removeExclude = (pattern: string) => {
    onUpdateSettings({ exclude_patterns: excludes.filter((p) => p !== pattern) });
  };

  const handleSaveAlerts = (e: React.FormEvent) => {
    e.preventDefault();
    setAlertStatus(null);
    onUpdateSettings({
      alerts: {
        webhook_url: webhookUrl.trim(),
        volume_percent_threshold: volThreshold,
        growth_gb_threshold: growthThreshold,
      },
    });
    setAlertStatus({ kind: 'ok', text: 'Alert settings saved' });
  };

  const handleTestAlert = async () => {
    setAlertStatus(null);
    setTestingAlert(true);
    try {
      await sendTestAlert(webhookUrl.trim());
      setAlertStatus({ kind: 'ok', text: 'Test notification delivered' });
    } catch (err: unknown) {
      setAlertStatus({ kind: 'error', text: err instanceof Error ? err.message : 'Webhook test failed' });
    } finally {
      setTestingAlert(false);
    }
  };

  return (
    <div className="settings-container">
      <div className="settings-stack">
        <div className="settings-grid">
          <div className="panel-box">
            <h3>Visualization</h3>

            <div className="setting-row">
              <div>
                <div className="setting-title">Treemap shading</div>
                <div className="setting-desc">Parabolic 3D cushion ridges or flat tiles</div>
              </div>
              <select
                className="dsm-select"
                aria-label="Treemap shading"
                value={settings.treemap_shading}
                onChange={(e) => onUpdateSettings({ treemap_shading: e.target.value as 'cushion' | 'flat' })}
              >
                <option value="cushion">Cushion 3D</option>
                <option value="flat">Flat</option>
              </select>
            </div>

            <div className="setting-row">
              <div>
                <div className="setting-title">Color scheme</div>
                <div className="setting-desc">Group hues by extension, file class, branch, or depth</div>
              </div>
              <select
                className="dsm-select"
                aria-label="Color scheme"
                value={settings.treemap_color_by}
                onChange={(e) =>
                  onUpdateSettings({ treemap_color_by: e.target.value as TreemapColorBy })
                }
              >
                <option value="extension">File extension</option>
                <option value="class">File class</option>
                <option value="folder">Folder branch</option>
                <option value="depth">Tree depth</option>
              </select>
            </div>

            <div className="setting-row">
              <div>
                <div className="setting-title">Minimum tile area</div>
                <div className="setting-desc">Skip tiny tiles under this pixel threshold</div>
              </div>
              <select
                className="dsm-select"
                aria-label="Minimum tile area"
                value={settings.min_rect_size}
                onChange={(e) => onUpdateSettings({ min_rect_size: Number(e.target.value) })}
              >
                <option value={1}>1 px² (dense)</option>
                <option value={4}>4 px² (balanced)</option>
                <option value={16}>16 px² (coarse)</option>
              </select>
            </div>

            <div className="setting-row">
              <div>
                <div className="setting-title">Theme</div>
                <div className="setting-desc">Dark or light workspace appearance</div>
              </div>
              <button
                type="button"
                className="dsm-btn"
                onClick={() => onUpdateSettings({ theme: settings.theme === 'dark' ? 'light' : 'dark' })}
              >
                {settings.theme === 'dark' ? <Sun size={16} strokeWidth={1.5} /> : <Moon size={16} strokeWidth={1.5} />}
                <span>{settings.theme === 'dark' ? 'Switch to light' : 'Switch to dark'}</span>
              </button>
            </div>
          </div>

          <div className="panel-box">
            <h3>Scanner accuracy & retention</h3>

            <div className="setting-row">
              <div>
                <div className="setting-title">Skip Synology snapshots</div>
                <div className="setting-desc">Exclude #snapshot and @sharesnap trees</div>
              </div>
              <button
                type="button"
                role="switch"
                aria-checked={settings.skip_snapshots}
                aria-label="Skip Synology snapshots"
                className="toggle-switch"
                onClick={() => onUpdateSettings({ skip_snapshots: !settings.skip_snapshots })}
              >
                <span className="toggle-thumb" />
              </button>
            </div>

            <div className="setting-row">
              <div>
                <div className="setting-title">Stay on single filesystem</div>
                <div className="setting-desc">Do not cross mount boundaries</div>
              </div>
              <button
                type="button"
                role="switch"
                aria-checked={settings.one_filesystem}
                aria-label="Stay on single filesystem"
                className="toggle-switch"
                onClick={() => onUpdateSettings({ one_filesystem: !settings.one_filesystem })}
              >
                <span className="toggle-thumb" />
              </button>
            </div>

            <div className="setting-row">
              <div>
                <label htmlFor="scan-dsm-internals-checkbox" className="setting-title">
                  Include DSM system folders
                </label>
                <div className="setting-desc">
                  Measure @eaDir, @docker, and #recycle for Bloat Radar
                </div>
              </div>
              <input
                id="scan-dsm-internals-checkbox"
                type="checkbox"
                className="dsm-checkbox"
                aria-label="Include DSM system folders"
                checked={settings.scan_dsm_internals ?? true}
                onChange={(e) => onUpdateSettings({ scan_dsm_internals: e.target.checked })}
              />
            </div>

            <div className="setting-row">
              <div>
                <label htmlFor="stale-access-days-select" className="setting-title">
                  Stale file age
                </label>
                <div className="setting-desc">Mark untouched files as stale in Bloat Radar</div>
              </div>
              <select
                id="stale-access-days-select"
                className="dsm-select"
                aria-label="Stale file age"
                value={staleAccessDays}
                onChange={(e) => onUpdateSettings({ stale_access_days: Number(e.target.value) })}
              >
                {![90, 180, 365, 730].includes(staleAccessDays) && (
                  <option value={staleAccessDays}>{staleAccessDays} days</option>
                )}
                <option value={90}>90 days</option>
                <option value={180}>180 days</option>
                <option value={365}>365 days</option>
                <option value={730}>730 days</option>
              </select>
            </div>

            <div className="setting-row">
              <div>
                <div className="setting-title">Maximum snapshots kept</div>
                <div className="setting-desc">Auto-prune oldest SQLite snapshots</div>
              </div>
              <select
                className="dsm-select"
                aria-label="Maximum snapshots kept"
                value={settings.max_snapshots}
                onChange={(e) => onUpdateSettings({ max_snapshots: Number(e.target.value) })}
              >
                <option value={10}>10 snapshots</option>
                <option value={25}>25 snapshots</option>
                <option value={50}>50 snapshots</option>
                <option value={100}>100 snapshots</option>
              </select>
            </div>

            <div className="setting-row">
              <div>
                <div className="setting-title">Retention window</div>
                <div className="setting-desc">Expire snapshots older than this</div>
              </div>
              <div style={{ display: 'flex', alignItems: 'center', gap: '8px' }}>
                <select
                  className="dsm-select"
                  aria-label="Retention window"
                  value={settings.retention_days}
                  onChange={(e) => onUpdateSettings({ retention_days: Number(e.target.value) })}
                >
                  <option value={7}>7 days</option>
                  <option value={30}>30 days</option>
                  <option value={90}>90 days</option>
                  <option value={365}>365 days</option>
                </select>
                <button type="button" className="dsm-btn" onClick={handlePrune}>
                  <Trash2 size={14} strokeWidth={1.5} />
                  <span>Prune</span>
                </button>
              </div>
            </div>

            {pruneResult && (
              <div className="text-secondary" style={{ fontSize: '12px', marginTop: '8px' }}>
                {pruneResult}
              </div>
            )}
          </div>
        </div>

        <div className="settings-grid">
          <div className="panel-box">
            <h3>Excluded paths & patterns</h3>
            <p className="text-secondary" style={{ fontSize: '12px', marginBottom: '12px' }}>
              Skip folders during scans. Enter a name, glob (<code>*.sparsebundle</code>), or path (<code>/volume1/Plex/Cache</code>).
            </p>

            <form
              className="exclude-form"
              onSubmit={(e) => {
                e.preventDefault();
                addExclude(newPattern);
              }}
            >
              <input
                type="text"
                className="dsm-input mono"
                style={{ flex: 1 }}
                placeholder="node_modules or /volume1/cache"
                aria-label="Add exclude pattern or path"
                value={newPattern}
                onChange={(e) => setNewPattern(e.target.value)}
              />
              <button type="submit" className="dsm-btn" disabled={!newPattern.trim()}>
                <Plus size={14} strokeWidth={1.75} aria-hidden="true" />
                <span>Add</span>
              </button>
            </form>

            <div className="chip-row" aria-label="Quick add common exclusions">
              {EXCLUDE_PRESETS.filter((p) => !excludes.includes(p)).map((preset) => (
                <button
                  key={preset}
                  type="button"
                  className="chip chip-preset mono"
                  onClick={() => addExclude(preset)}
                >
                  + {preset}
                </button>
              ))}
            </div>

            {excludes.length > 0 ? (
              <div className="chip-row" style={{ marginTop: '12px' }} aria-label="Active exclusions">
                {excludes.map((pat) => (
                  <span key={pat} className="chip chip-active mono">
                    <span>{pat}</span>
                    <button
                      type="button"
                      className="chip-remove"
                      onClick={() => removeExclude(pat)}
                      aria-label={`Remove exclusion ${pat}`}
                    >
                      <X size={12} strokeWidth={1.75} aria-hidden="true" />
                    </button>
                  </span>
                ))}
              </div>
            ) : (
              <p className="text-muted" style={{ fontSize: '12px', marginTop: '12px' }}>
                No custom exclusions configured.
              </p>
            )}
          </div>

          <div className="panel-box">
            <div style={{ display: 'flex', alignItems: 'center', gap: '8px', marginBottom: '12px' }}>
              <Bell size={16} strokeWidth={1.5} className="text-secondary" aria-hidden="true" />
              <h3 style={{ margin: 0 }}>Threshold alerts</h3>
            </div>
            <p className="text-secondary" style={{ fontSize: '12px', marginBottom: '12px' }}>
              Post to a webhook (Slack, Discord, ntfy, or JSON) when a scheduled scan crosses a limit.
            </p>

            <form onSubmit={handleSaveAlerts}>
              <div className="setting-row" style={{ flexDirection: 'column', alignItems: 'stretch', gap: '6px' }}>
                <label htmlFor="webhook-url-input" className="setting-title">Webhook URL</label>
                <input
                  id="webhook-url-input"
                  type="url"
                  className="dsm-input mono"
                  placeholder="https://hooks.slack.com/services/..."
                  value={webhookUrl}
                  onChange={(e) => setWebhookUrl(e.target.value)}
                />
              </div>

              <div className="setting-row">
                <div>
                  <div className="setting-title">Volume capacity alert</div>
                  <div className="setting-desc">Notify when volume usage reaches this level</div>
                </div>
                <select
                  className="dsm-select"
                  aria-label="Volume capacity alert threshold"
                  value={volThreshold}
                  onChange={(e) => setVolThreshold(Number(e.target.value))}
                >
                  <option value={0}>Off</option>
                  <option value={75}>75%</option>
                  <option value={80}>80%</option>
                  <option value={85}>85%</option>
                  <option value={90}>90%</option>
                  <option value={95}>95%</option>
                </select>
              </div>

              <div className="setting-row">
                <div>
                  <div className="setting-title">Single-scan growth alert</div>
                  <div className="setting-desc">Notify when scanned size jumps since previous run</div>
                </div>
                <select
                  className="dsm-select"
                  aria-label="Single-scan growth alert threshold"
                  value={growthThreshold}
                  onChange={(e) => setGrowthThreshold(Number(e.target.value))}
                >
                  <option value={0}>Off</option>
                  <option value={10}>10 GB</option>
                  <option value={25}>25 GB</option>
                  <option value={50}>50 GB</option>
                  <option value={100}>100 GB</option>
                  <option value={250}>250 GB</option>
                </select>
              </div>

              <div className="summary-actions" style={{ marginTop: '12px' }}>
                <button type="submit" className="dsm-btn dsm-btn-primary">
                  Save alerts
                </button>
                <button
                  type="button"
                  className="dsm-btn"
                  disabled={!webhookUrl.trim() || testingAlert}
                  onClick={handleTestAlert}
                >
                  <Send size={13} strokeWidth={1.5} aria-hidden="true" />
                  <span>{testingAlert ? 'Sending' : 'Send test'}</span>
                </button>
              </div>

              {alertStatus && (
                <div
                  className={alertStatus.kind === 'ok' ? 'text-positive' : 'text-danger'}
                  style={{ fontSize: '12px', marginTop: '8px' }}
                  role="status"
                >
                  {alertStatus.text}
                </div>
              )}
            </form>
          </div>
        </div>

        <AccessPanel enabled={authEnabled} onChanged={onAuthChanged} onSignedOut={onSignedOut} />

        <div className="panel-box">
          <h3>Package Center source</h3>
          <p className="text-secondary" style={{ fontSize: '13px' }}>
            Add the community source in DSM Package Center under Settings ➔ Package Sources:
          </p>

          <div className="repo-url-display">
            <code>https://cpan.zip</code>
            <button type="button" className="dsm-btn dsm-btn-sm" onClick={handleCopyRepo}>
              {copied ? <Check size={14} strokeWidth={1.5} /> : <Copy size={14} strokeWidth={1.5} />}
              <span>{copied ? 'Copied' : 'Copy'}</span>
            </button>
          </div>
        </div>
      </div>
    </div>
  );
};
