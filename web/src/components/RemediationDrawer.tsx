import React, { useEffect, useMemo, useRef, useState } from 'react';
import { AlertTriangle, Eye, Play, X } from 'lucide-react';
import {
  RemediationAction,
  RemediationOp,
  RemediationOutcome,
  RemediationPlan,
} from '../types';
import { executeRemediation, formatBytes, planRemediation } from '../api/client';

interface RemediationDrawerProps {
  operations: RemediationOp[];
  scanRoot: string;
  onClearSelection: () => void;
  onExecuted: (action: RemediationAction, outcome: RemediationOutcome) => void;
}

const ACTION_LABELS: Record<RemediationAction, string> = {
  recycle: 'Move to #recycle',
  reflink: 'Reflink Btrfs extents',
  hardlink: 'Replace with hardlink',
  delete: 'Permanent delete',
};

export const RemediationDrawer: React.FC<RemediationDrawerProps> = ({
  operations,
  scanRoot,
  onClearSelection,
  onExecuted,
}) => {
  const [action, setAction] = useState<RemediationAction>('recycle');
  const [confirmPermanent, setConfirmPermanent] = useState(false);
  const [createRecycleIfMissing, setCreateRecycleIfMissing] = useState(false);

  const [plan, setPlan] = useState<RemediationPlan | null>(null);
  const [planning, setPlanning] = useState(false);
  const [planError, setPlanError] = useState<string | null>(null);

  const [executing, setExecuting] = useState(false);
  const [execError, setExecError] = useState<string | null>(null);
  const [dryRunOutcome, setDryRunOutcome] = useState<RemediationOutcome | null>(null);

  const dryRunDialogRef = useRef<HTMLDialogElement | null>(null);
  const dryRunCloseBtnRef = useRef<HTMLButtonElement | null>(null);
  const dryRunBackdropDownRef = useRef(false);

  const totalTargets = useMemo(
    () => operations.reduce((sum, op) => sum + op.target_paths.length, 0),
    [operations],
  );

  useEffect(() => {
    if (action !== 'delete') {
      setConfirmPermanent(false);
    }
  }, [action]);

  useEffect(() => {
    if (operations.length === 0 || totalTargets === 0) {
      setPlan(null);
      setPlanError(null);
      return;
    }

    const controller = new AbortController();
    const timer = window.setTimeout(() => {
      setPlanning(true);
      setPlanError(null);
      planRemediation(
        {
          action,
          dry_run: true,
          confirm_permanent: false,
          create_recycle_if_missing: createRecycleIfMissing,
          scan_root: scanRoot,
          operations,
        },
        controller.signal,
      )
        .then((res) => {
          if (!controller.signal.aborted) {
            setPlan(res);
          }
        })
        .catch((err: unknown) => {
          if (controller.signal.aborted) return;
          if (err instanceof DOMException && err.name === 'AbortError') return;
          setPlan(null);
          setPlanError(err instanceof Error ? err.message : 'Failed to plan remediation');
        })
        .finally(() => {
          if (!controller.signal.aborted) {
            setPlanning(false);
          }
        });
    }, 150);

    return () => {
      window.clearTimeout(timer);
      controller.abort();
    };
  }, [operations, totalTargets, action, createRecycleIfMissing, scanRoot]);

  if (totalTargets === 0) return null;

  const handleDryRun = async () => {
    setExecuting(true);
    setExecError(null);
    try {
      const outcome = await executeRemediation({
        action,
        dry_run: true,
        confirm_permanent: action === 'delete' ? confirmPermanent : false,
        create_recycle_if_missing: createRecycleIfMissing,
        scan_root: scanRoot,
        operations,
      });
      setDryRunOutcome(outcome);
      dryRunDialogRef.current?.showModal();
      dryRunCloseBtnRef.current?.focus();
    } catch (err: unknown) {
      setExecError(err instanceof Error ? err.message : 'Dry run failed');
    } finally {
      setExecuting(false);
    }
  };

  const handleExecute = async () => {
    if (action === 'delete' && !confirmPermanent) return;
    setExecuting(true);
    setExecError(null);
    try {
      const outcome = await executeRemediation({
        action,
        dry_run: false,
        confirm_permanent: action === 'delete' ? confirmPermanent : false,
        create_recycle_if_missing: createRecycleIfMissing,
        scan_root: scanRoot,
        operations,
      });
      onExecuted(action, outcome);
    } catch (err: unknown) {
      setExecError(err instanceof Error ? err.message : 'Remediation failed');
    } finally {
      setExecuting(false);
    }
  };

  const canExecute =
    !planning &&
    !executing &&
    Boolean(plan && plan.eligible_count > 0) &&
    (action !== 'delete' || confirmPermanent);

  const notReadyCount = dryRunOutcome
    ? dryRunOutcome.results.filter((r) => !r.succeeded).length
    : 0;

  return (
    <>
      <aside className="remediation-drawer" aria-label="Remediation plan">
        <div className="remediation-drawer-main">
          <div className="remediation-summary">
            <div className="remediation-count">
              <strong>
                {totalTargets} {totalTargets === 1 ? 'target' : 'targets'}
              </strong>
              <span className="text-muted">
                in {operations.length} {operations.length === 1 ? 'group' : 'groups'}
              </span>
              <button
                type="button"
                className="dsm-btn dsm-btn-sm"
                onClick={onClearSelection}
                disabled={executing}
              >
                <X size={12} strokeWidth={1.75} aria-hidden="true" />
                <span>Clear</span>
              </button>
            </div>

            {plan && (
              <div className="remediation-metrics tabular">
                <div className="remediation-metric">
                  <span className="text-muted">Apparent saved</span>
                  <strong>{formatBytes(plan.apparent_bytes)}</strong>
                </div>
                <div className="remediation-metric">
                  <span className="text-muted">Physical freed</span>
                  <strong className={plan.physical_freed_bytes > 0 ? 'text-positive' : ''}>
                    {formatBytes(plan.physical_freed_bytes)}
                  </strong>
                </div>
                <div className="remediation-metric">
                  <span className="text-muted">Eligible</span>
                  <strong>
                    {plan.eligible_count}/{totalTargets}
                  </strong>
                </div>
              </div>
            )}
          </div>

          <div className="remediation-controls">
            <select
              className="dsm-select"
              aria-label="Remediation action"
              value={action}
              onChange={(e) => setAction(e.target.value as RemediationAction)}
              disabled={executing}
            >
              {(Object.keys(ACTION_LABELS) as RemediationAction[]).map((key) => (
                <option key={key} value={key}>
                  {ACTION_LABELS[key]}
                </option>
              ))}
            </select>

            {action === 'recycle' && (
              <label className="dsm-check-label">
                <input
                  type="checkbox"
                  checked={createRecycleIfMissing}
                  onChange={(e) => setCreateRecycleIfMissing(e.target.checked)}
                  disabled={executing}
                />
                <span>Create #recycle if missing</span>
              </label>
            )}

            {action === 'delete' && (
              <label className="dsm-check-label text-danger">
                <input
                  type="checkbox"
                  checked={confirmPermanent}
                  onChange={(e) => setConfirmPermanent(e.target.checked)}
                  disabled={executing}
                />
                <span>Confirm permanent delete</span>
              </label>
            )}

            <button
              type="button"
              className="dsm-btn"
              onClick={handleDryRun}
              disabled={planning || executing}
            >
              <Eye size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>Dry run</span>
            </button>

            <button
              type="button"
              className={`dsm-btn ${action === 'delete' ? 'dsm-btn-danger' : 'dsm-btn-primary'}`}
              onClick={handleExecute}
              disabled={!canExecute}
            >
              <Play size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>{executing ? 'Running' : 'Execute'}</span>
            </button>
          </div>
        </div>

        {(planning || planError || execError || (plan && (plan.pinned_bytes > 0 || plan.warnings.length > 0))) && (
          <div className="remediation-notices">
            {planning && <span className="text-muted">Calculating physical space freed…</span>}
            {plan && plan.pinned_bytes > 0 && (
              <span className="remediation-notice text-warn">
                <AlertTriangle size={13} strokeWidth={1.75} aria-hidden="true" />
                <span>
                  {formatBytes(plan.pinned_bytes)} pinned by snapshots or shared extents.
                </span>
              </span>
            )}
            {plan?.warnings.map((w, idx) => (
              <span key={idx} className="remediation-notice text-warn">
                <AlertTriangle size={13} strokeWidth={1.75} aria-hidden="true" />
                <span>{w}</span>
              </span>
            ))}
            {planError && <span className="text-danger">{planError}</span>}
            {execError && <span className="text-danger">{execError}</span>}
          </div>
        )}
      </aside>

      <dialog
        ref={dryRunDialogRef}
        aria-labelledby="dry-run-dialog-title"
        className="dsm-dialog"
        onMouseDown={(e) => {
          dryRunBackdropDownRef.current = e.target === dryRunDialogRef.current;
        }}
        onClick={(e) => {
          if (dryRunBackdropDownRef.current && e.target === dryRunDialogRef.current) {
            dryRunDialogRef.current?.close();
          }
          dryRunBackdropDownRef.current = false;
        }}
      >
        <div className="dsm-dialog-head">
          <h1 id="dry-run-dialog-title" className="dsm-dialog-title">
            Dry run preview
          </h1>
          <form method="dialog">
            <button ref={dryRunCloseBtnRef} type="submit" className="dsm-btn dsm-btn-sm" autoFocus>
              Close
            </button>
          </form>
        </div>

        {dryRunOutcome && (
          <div className="dsm-dialog-body">
            <div className="diff-stats-strip" style={{ marginBottom: '12px' }}>
              <div className="diff-stat-item">
                <span>Action</span>
                <strong>{ACTION_LABELS[action]}</strong>
              </div>
              <div className="diff-stat-item">
                <span>Planned</span>
                <strong className="text-positive">{dryRunOutcome.succeeded}</strong>
              </div>
              <div className="diff-stat-item">
                <span>Skipped / failed</span>
                <strong className={notReadyCount > 0 ? 'text-warn' : ''}>
                  {notReadyCount}
                </strong>
              </div>
              <div className="diff-stat-item">
                <span>Apparent saved</span>
                <strong>{formatBytes(dryRunOutcome.apparent_bytes)}</strong>
              </div>
              <div className="diff-stat-item">
                <span>Physical freed</span>
                <strong>{formatBytes(dryRunOutcome.physical_freed_bytes)}</strong>
              </div>
            </div>

            <div className="table-scroll-wrapper" style={{ maxHeight: '52vh' }}>
              <table className="dsm-table">
                <thead>
                  <tr>
                    <th>Target</th>
                    <th>Destination / Keeper</th>
                    <th className="num">Apparent</th>
                    <th className="num">Physical freed</th>
                    <th>Status</th>
                  </tr>
                </thead>
                <tbody>
                  {dryRunOutcome.results.map((item) => (
                    <tr key={`${item.group_id}:${item.target_path}`}>
                      <td className="mono" style={{ maxWidth: '280px', overflow: 'hidden', textOverflow: 'ellipsis' }} title={item.target_path}>
                        {item.target_path}
                      </td>
                      <td className="mono text-secondary" style={{ maxWidth: '260px', overflow: 'hidden', textOverflow: 'ellipsis' }} title={item.dest_path || item.keeper_path}>
                        {item.dest_path || item.keeper_path}
                      </td>
                      <td className="num tabular">{formatBytes(item.apparent_bytes)}</td>
                      <td className="num tabular">{formatBytes(item.physical_freed_bytes)}</td>
                      <td>
                        {item.succeeded ? (
                          <span className="text-positive">Ready</span>
                        ) : (
                          <span className="text-warn" title={item.error || undefined}>
                            {item.error || (item.skipped ? 'Skipped' : 'Ineligible')}
                          </span>
                        )}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>
        )}
      </dialog>
    </>
  );
};
