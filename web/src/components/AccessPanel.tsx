import React, { useState } from 'react';
import { LogOut, ShieldCheck, ShieldOff } from 'lucide-react';
import { logout, setAccessPassword } from '../api/client';

interface AccessPanelProps {
  enabled: boolean;
  onChanged: (enabled: boolean) => void;
  onSignedOut: () => void;
}

type Mode = 'idle' | 'enable' | 'change' | 'disable';

export const AccessPanel: React.FC<AccessPanelProps> = ({ enabled, onChanged, onSignedOut }) => {
  const [mode, setMode] = useState<Mode>('idle');
  const [current, setCurrent] = useState('');
  const [next, setNext] = useState('');
  const [confirm, setConfirm] = useState('');
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<{ kind: 'ok' | 'error'; text: string } | null>(null);

  const reset = (m: Mode = 'idle') => {
    setMode(m);
    setCurrent('');
    setNext('');
    setConfirm('');
  };

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    setMessage(null);
    const removing = mode === 'disable';
    if (!removing) {
      if (next.length < 6) {
        setMessage({ kind: 'error', text: 'Use at least 6 characters' });
        return;
      }
      if (next !== confirm) {
        setMessage({ kind: 'error', text: 'Passwords do not match' });
        return;
      }
    }
    setBusy(true);
    try {
      const nowEnabled = await setAccessPassword(current, removing ? '' : next);
      onChanged(nowEnabled);
      setMessage({
        kind: 'ok',
        text: removing ? 'Access password removed' : mode === 'change' ? 'Password changed. Other browsers were signed out.' : 'Access password turned on',
      });
      reset();
    } catch (err: unknown) {
      setMessage({ kind: 'error', text: err instanceof Error ? err.message : 'Update failed' });
    } finally {
      setBusy(false);
    }
  };

  const handleSignOut = async () => {
    await logout();
    onSignedOut();
  };

  return (
    <div className="panel-box">
      <h3>Access</h3>

      <div className="setting-row">
        <div style={{ display: 'flex', gap: '12px', alignItems: 'flex-start' }}>
          <span className={enabled ? 'text-positive' : 'text-warn'} style={{ marginTop: '2px' }}>
            {enabled ? <ShieldCheck size={18} strokeWidth={1.5} /> : <ShieldOff size={18} strokeWidth={1.5} />}
          </span>
          <div>
            <div className="setting-title">Access password {enabled ? 'on' : 'off'}</div>
            <div className="setting-desc">
              {enabled
                ? 'Folder and file names are only visible after signing in. Sessions last 30 days.'
                : 'Anyone who can reach this NAS on port 8742 can browse folder and file names.'}
            </div>
          </div>
        </div>
        {mode === 'idle' && (
          <div style={{ display: 'flex', gap: '8px', flexShrink: 0 }}>
            {enabled ? (
              <>
                <button type="button" className="dsm-btn" onClick={() => reset('change')}>Change</button>
                <button type="button" className="dsm-btn" onClick={() => reset('disable')}>Turn off</button>
                <button type="button" className="dsm-btn" onClick={handleSignOut}>
                  <LogOut size={14} strokeWidth={1.5} />
                  <span>Sign out</span>
                </button>
              </>
            ) : (
              <button type="button" className="dsm-btn dsm-btn-primary" onClick={() => reset('enable')}>
                Set password
              </button>
            )}
          </div>
        )}
      </div>

      {mode !== 'idle' && (
        <form className="access-form" onSubmit={submit}>
          {(mode === 'change' || mode === 'disable') && (
            <input
              type="password"
              className="dsm-input"
              placeholder="Current password"
              aria-label="Current password"
              autoComplete="current-password"
              autoFocus
              value={current}
              onChange={(e) => setCurrent(e.target.value)}
            />
          )}
          {mode !== 'disable' && (
            <>
              <input
                type="password"
                className="dsm-input"
                placeholder="New password"
                aria-label="New password"
                autoComplete="new-password"
                autoFocus={mode === 'enable'}
                value={next}
                onChange={(e) => setNext(e.target.value)}
              />
              <input
                type="password"
                className="dsm-input"
                placeholder="Confirm new password"
                aria-label="Confirm new password"
                autoComplete="new-password"
                value={confirm}
                onChange={(e) => setConfirm(e.target.value)}
              />
            </>
          )}
          <div style={{ display: 'flex', gap: '8px' }}>
            <button
              type="submit"
              className={`dsm-btn ${mode === 'disable' ? 'dsm-btn-danger' : 'dsm-btn-primary'}`}
              disabled={busy}
            >
              {mode === 'enable' ? 'Turn on' : mode === 'change' ? 'Save password' : 'Remove password'}
            </button>
            <button type="button" className="dsm-btn" onClick={() => reset()} disabled={busy}>
              Cancel
            </button>
          </div>
        </form>
      )}

      {message && (
        <div className={message.kind === 'ok' ? 'text-positive' : 'text-danger'} style={{ fontSize: '12px', marginTop: '8px' }}>
          {message.text}
        </div>
      )}

      <p className="setting-desc" style={{ marginTop: '12px' }}>
        Forgot the password? Uninstall SynDirStat in Package Center with its data removed, then reinstall. Scan history is lost.
      </p>
    </div>
  );
};
