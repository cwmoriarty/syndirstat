import React, { useEffect, useId, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  Contrast,
  RotateCcw,
  Shield,
  ZoomIn,
  ZoomOut,
} from 'lucide-react';
import { DuplicateGroup, DuplicateItem } from '../types';
import { formatBytes, getMediaImageUrl } from '../api/client';

interface ImageDiffLoupeProps {
  group: DuplicateGroup | null;
  onClose: () => void;
}

const ZOOM_PRESETS = [1, 2, 4, 8];

function formatExifDate(ts?: number): string | null {
  if (!ts) return null;
  const d = new Date(ts * 1000);
  if (Number.isNaN(d.getTime())) return null;
  return d.toLocaleString();
}

function ImageMetaBar({ item, roleLabel }: { item: DuplicateItem; roleLabel: string }) {
  const exifDate = formatExifDate(item.exif_timestamp);
  return (
    <div className="media-meta-bar">
      <div className="media-meta-head">
        <span className={`dsm-badge ${item.is_keeper ? 'dsm-badge-positive' : ''}`}>
          {item.locked_keeper && <Shield size={11} strokeWidth={1.75} aria-hidden="true" />}
          <span>{roleLabel}</span>
        </span>
        {item.similarity_pct !== undefined && (
          <span className="dsm-badge dsm-badge-accent tabular">
            {item.similarity_pct.toFixed(1)}% match
          </span>
        )}
        {item.corrupt ? (
          <span
            className="dsm-badge dsm-badge-danger"
            title={item.defect_reason || 'Corrupt image file'}
          >
            <AlertTriangle size={11} strokeWidth={1.75} aria-hidden="true" />
            <span>Corrupt{item.defect_reason ? `: ${item.defect_reason}` : ''}</span>
          </span>
        ) : (
          <span className="dsm-badge">Intact</span>
        )}
      </div>

      <div className="media-meta-path mono" title={item.path}>
        {item.path}
      </div>

      <div className="media-meta-specs tabular">
        <span>
          {item.width && item.height ? `${item.width}×${item.height}` : 'Dimensions —'}
        </span>
        <span>·</span>
        <span>{formatBytes(item.size)}</span>
        <span>·</span>
        <span>{item.lossless ? 'Lossless' : 'Lossy'}</span>
        <span>·</span>
        <span>{item.exif_fields ? `${item.exif_fields} EXIF tags` : 'No EXIF'}</span>
        {exifDate && (
          <>
            <span>·</span>
            <span>{exifDate}</span>
          </>
        )}
      </div>
    </div>
  );
}

export const ImageDiffLoupe: React.FC<ImageDiffLoupeProps> = ({ group, onClose }) => {
  const titleId = useId();
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const closeBtnRef = useRef<HTMLButtonElement | null>(null);
  const backdropMouseDownRef = useRef(false);
  const stageGridRef = useRef<HTMLDivElement | null>(null);
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const leftImgRef = useRef<HTMLImageElement | null>(null);
  const rightImgRef = useRef<HTMLImageElement | null>(null);
  const diffCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const zoomRef = useRef<number>(1);

  const dragStateRef = useRef<{
    pointerId: number;
    startX: number;
    startY: number;
    originX: number;
    originY: number;
  } | null>(null);

  const keeper = useMemo(() => {
    if (!group || group.items.length === 0) return null;
    return group.items.find((i) => i.is_keeper) ?? group.items[0];
  }, [group]);

  const candidates = useMemo(() => {
    if (!group || !keeper) return [];
    return group.items.filter((i) => i.path !== keeper.path);
  }, [group, keeper]);

  const [selectedRightPath, setSelectedRightPath] = useState<string>('');
  const [zoom, setZoom] = useState<number>(1);
  const [pan, setPan] = useState<{ x: number; y: number }>({ x: 0, y: 0 });
  const [isDragging, setIsDragging] = useState(false);
  const [showDiff, setShowDiff] = useState(false);

  const [leftStatus, setLeftStatus] = useState<'loading' | 'ready' | 'error'>('loading');
  const [rightStatus, setRightStatus] = useState<'loading' | 'ready' | 'error'>('loading');
  const [diffSummary, setDiffSummary] = useState<{ changedPct: number; maxDelta: number } | null>(null);

  const rightItem = useMemo(() => {
    if (candidates.length === 0) return null;
    return candidates.find((c) => c.path === selectedRightPath) ?? candidates[0];
  }, [candidates, selectedRightPath]);

  // Open / close native modal <dialog>
  useEffect(() => {
    const dialog = dialogRef.current;
    if (!dialog) return;
    if (group) {
      if (!dialog.open) {
        dialog.showModal();
        closeBtnRef.current?.focus();
      }
    } else {
      dragStateRef.current = null;
      setIsDragging(false);
      if (diffCanvasRef.current) {
        diffCanvasRef.current.width = 0;
        diffCanvasRef.current.height = 0;
      }
      if (dialog.open) {
        dialog.close();
      }
    }
  }, [group]);

  // Clear diff canvas on unmount
  useEffect(() => {
    return () => {
      if (diffCanvasRef.current) {
        diffCanvasRef.current.width = 0;
        diffCanvasRef.current.height = 0;
      }
    };
  }, []);

  // Reset state when switching groups
  useEffect(() => {
    dragStateRef.current = null;
    setIsDragging(false);
    zoomRef.current = 1;
    setSelectedRightPath(candidates[0]?.path ?? '');
    setZoom(1);
    setPan({ x: 0, y: 0 });
    setShowDiff(false);
    setDiffSummary(null);
  }, [group?.id, candidates]);

  const clampPan = (p: { x: number; y: number }, z: number): { x: number; y: number } => {
    if (z <= 1) return { x: 0, y: 0 };
    const vp = viewportRef.current;
    const w = vp?.clientWidth ?? 480;
    const h = vp?.clientHeight ?? 400;
    const maxX = Math.max(0, (w * (z - 1)) / 2);
    const maxY = Math.max(0, (h * (z - 1)) / 2);
    return {
      x: Math.max(-maxX, Math.min(maxX, p.x)),
      y: Math.max(-maxY, Math.min(maxY, p.y)),
    };
  };

  const applyZoom = (nextRaw: number) => {
    const nextZoom = Math.min(8, Math.max(1, Number(nextRaw.toFixed(2))));
    zoomRef.current = nextZoom;
    setZoom(nextZoom);
    setPan((prev) => clampPan(prev, nextZoom));
  };

  // Reset image status when either source changes
  useEffect(() => {
    setLeftStatus(keeper ? 'loading' : 'error');
  }, [keeper?.path]);

  useEffect(() => {
    setRightStatus(rightItem ? 'loading' : 'error');
    setDiffSummary(null);
  }, [rightItem?.path]);

  // Non-passive wheel handler for smooth synchronized zoom
  useEffect(() => {
    const container = stageGridRef.current;
    if (!container || !group) return;
    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      const factor = e.deltaY < 0 ? 1.18 : 1 / 1.18;
      applyZoom(zoomRef.current * factor);
    };
    container.addEventListener('wheel', onWheel, { passive: false });
    return () => container.removeEventListener('wheel', onWheel);
  }, [group]);

  // Compute amplified false-color pixel difference map onto diffCanvasRef
  useEffect(() => {
    const outCanvas = diffCanvasRef.current;
    if (!showDiff || leftStatus !== 'ready' || rightStatus !== 'ready') {
      if (outCanvas) {
        outCanvas.width = 0;
        outCanvas.height = 0;
      }
      return;
    }
    const imgA = leftImgRef.current;
    const imgB = rightImgRef.current;
    if (!imgA || !imgB || !outCanvas) return;
    if (!imgA.naturalWidth || !imgA.naturalHeight || !imgB.naturalWidth || !imgB.naturalHeight) return;

    const scale = Math.min(1, 1024 / Math.max(imgA.naturalWidth, imgA.naturalHeight));
    const w = Math.max(1, Math.round(imgA.naturalWidth * scale));
    const h = Math.max(1, Math.round(imgA.naturalHeight * scale));

    const offA = document.createElement('canvas');
    offA.width = w;
    offA.height = h;
    const ctxA = offA.getContext('2d');

    const offB = document.createElement('canvas');
    offB.width = w;
    offB.height = h;
    const ctxB = offB.getContext('2d');

    const outCtx = outCanvas.getContext('2d');
    if (!ctxA || !ctxB || !outCtx) {
      offA.width = 0;
      offA.height = 0;
      offB.width = 0;
      offB.height = 0;
      return;
    }

    ctxA.drawImage(imgA, 0, 0, w, h);

    // Draw duplicate centered using aspect-preserving contain math so differing aspect ratios aren't stretched
    const scaleB = Math.min(w / imgB.naturalWidth, h / imgB.naturalHeight);
    const drawW = imgB.naturalWidth * scaleB;
    const drawH = imgB.naturalHeight * scaleB;
    const drawX = (w - drawW) / 2;
    const drawY = (h - drawH) / 2;
    ctxB.clearRect(0, 0, w, h);
    ctxB.drawImage(imgB, drawX, drawY, drawW, drawH);

    const dataA = ctxA.getImageData(0, 0, w, h).data;
    const dataB = ctxB.getImageData(0, 0, w, h).data;

    outCanvas.width = w;
    outCanvas.height = h;
    const outImg = outCtx.createImageData(w, h);
    const out = outImg.data;

    let changedCount = 0;
    let maxDelta = 0;
    const totalPixels = w * h;

    for (let i = 0; i < dataA.length; i += 4) {
      const dr = Math.abs(dataA[i] - dataB[i]);
      const dg = Math.abs(dataA[i + 1] - dataB[i + 1]);
      const db = Math.abs(dataA[i + 2] - dataB[i + 2]);
      const d = Math.max(dr, dg, db);
      if (d > maxDelta) maxDelta = d;

      if (d <= 3) {
        const luma = Math.round((dataA[i] * 0.299 + dataA[i + 1] * 0.587 + dataA[i + 2] * 0.114) * 0.22);
        out[i] = luma;
        out[i + 1] = luma;
        out[i + 2] = luma;
        out[i + 3] = 255;
      } else {
        changedCount++;
        const t = Math.min(1, (d * 4.5) / 255);
        // False-color heatmap: cyan -> amber -> magenta, tinted with amplified channel deltas
        if (t < 0.5) {
          const k = t * 2;
          out[i] = Math.min(255, Math.round(dr * 3 + k * 255));
          out[i + 1] = Math.min(255, Math.round(180 + dg * 2));
          out[i + 2] = Math.min(255, Math.round(255 * (1 - k * 0.6)));
        } else {
          const k = (t - 0.5) * 2;
          out[i] = 255;
          out[i + 1] = Math.min(255, Math.round(210 * (1 - k * 0.78)));
          out[i + 2] = Math.min(255, Math.round(k * 165 + db * 2));
        }
        out[i + 3] = 255;
      }
    }

    outCtx.putImageData(outImg, 0, 0);
    offA.width = 0;
    offA.height = 0;
    offB.width = 0;
    offB.height = 0;

    setDiffSummary({
      changedPct: totalPixels > 0 ? (changedCount / totalPixels) * 100 : 0,
      maxDelta,
    });

    return () => {
      outCanvas.width = 0;
      outCanvas.height = 0;
    };
  }, [showDiff, leftStatus, rightStatus, keeper?.path, rightItem?.path]);

  const handleDialogClose = () => {
    dragStateRef.current = null;
    setIsDragging(false);
    if (diffCanvasRef.current) {
      diffCanvasRef.current.width = 0;
      diffCanvasRef.current.height = 0;
    }
    if (dialogRef.current) {
      dialogRef.current.returnValue = '';
    }
    onClose();
  };

  const handleDialogMouseDown = (e: React.MouseEvent<HTMLDialogElement>) => {
    backdropMouseDownRef.current = e.target === dialogRef.current;
  };

  const handleDialogClick = (e: React.MouseEvent<HTMLDialogElement>) => {
    if (backdropMouseDownRef.current && e.target === dialogRef.current) {
      dialogRef.current?.close();
    }
    backdropMouseDownRef.current = false;
  };

  const handlePointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0 || zoomRef.current <= 1) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    dragStateRef.current = {
      pointerId: e.pointerId,
      startX: e.clientX,
      startY: e.clientY,
      originX: pan.x,
      originY: pan.y,
    };
    setIsDragging(true);
  };

  const handlePointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    const st = dragStateRef.current;
    if (!st || st.pointerId !== e.pointerId || zoomRef.current <= 1) return;
    setPan(
      clampPan(
        {
          x: st.originX + (e.clientX - st.startX),
          y: st.originY + (e.clientY - st.startY),
        },
        zoomRef.current,
      ),
    );
  };

  const handlePointerUp = (e: React.PointerEvent<HTMLDivElement>) => {
    if (dragStateRef.current?.pointerId === e.pointerId) {
      dragStateRef.current = null;
      setIsDragging(false);
    }
  };

  const stepZoom = (delta: number) => {
    applyZoom(zoomRef.current + delta);
  };

  const resetView = () => {
    zoomRef.current = 1;
    setZoom(1);
    setPan({ x: 0, y: 0 });
  };

  const transformStyle: React.CSSProperties = {
    transform: `translate(${pan.x}px, ${pan.y}px) scale(${zoom})`,
    transformOrigin: 'center center',
  };

  return (
    <dialog
      ref={dialogRef}
      aria-labelledby={titleId}
      className="dsm-dialog dsm-dialog-wide"
      onClose={handleDialogClose}
      onMouseDown={handleDialogMouseDown}
      onClick={handleDialogClick}
    >
      <div className="dsm-dialog-head">
        <div className="media-dialog-title-wrap">
          <h1 id={titleId} className="dsm-dialog-title">
            Image Diff Loupe
          </h1>
          {group?.similarity_pct !== undefined && (
            <span className="dsm-badge dsm-badge-accent tabular">
              {group.similarity_pct.toFixed(1)}% group similarity
            </span>
          )}
        </div>

        <div className="media-dialog-toolbar">
          {candidates.length > 1 && rightItem && (
            <label className="keep-rule-field">
              <span className="tb-label">Compare</span>
              <select
                className="dsm-select dsm-select-sm"
                aria-label="Select duplicate image to compare"
                value={rightItem.path}
                onChange={(e) => setSelectedRightPath(e.target.value)}
              >
                {candidates.map((item, idx) => (
                  <option key={item.path} value={item.path}>
                    #{idx + 1} · {item.name} ({formatBytes(item.size)})
                  </option>
                ))}
              </select>
            </label>
          )}

          <div className="seg-control" role="group" aria-label="Zoom controls">
            <button
              type="button"
              className="seg-btn"
              onClick={() => stepZoom(-0.5)}
              disabled={zoom <= 1}
              aria-label="Zoom out"
              title="Zoom out"
            >
              <ZoomOut size={13} strokeWidth={1.75} aria-hidden="true" />
            </button>
            {ZOOM_PRESETS.map((z) => (
              <button
                key={z}
                type="button"
                className={`seg-btn tabular ${Math.abs(zoom - z) < 0.05 ? 'active' : ''}`}
                aria-pressed={zoom === z}
                onClick={() => applyZoom(z)}
              >
                {z}×
              </button>
            ))}
            <button
              type="button"
              className="seg-btn"
              onClick={() => stepZoom(0.5)}
              disabled={zoom >= 8}
              aria-label="Zoom in"
              title="Zoom in"
            >
              <ZoomIn size={13} strokeWidth={1.75} aria-hidden="true" />
            </button>
          </div>

          <button
            type="button"
            className="dsm-btn dsm-btn-sm"
            onClick={resetView}
            title="Reset pan and zoom"
          >
            <RotateCcw size={13} strokeWidth={1.75} aria-hidden="true" />
            <span>Reset</span>
          </button>

          <button
            type="button"
            className={`dsm-btn dsm-btn-sm ${showDiff ? 'dsm-btn-primary' : ''}`}
            aria-pressed={showDiff}
            onClick={() => setShowDiff((v) => !v)}
          >
            <Contrast size={13} strokeWidth={1.75} aria-hidden="true" />
            <span>Pixel Diff</span>
          </button>

          <form method="dialog">
            <button ref={closeBtnRef} type="submit" className="dsm-btn dsm-btn-sm" autoFocus>
              Close
            </button>
          </form>
        </div>
      </div>

      {keeper && rightItem && (
        <div className="dsm-dialog-body media-dialog-body">
          <div
            ref={stageGridRef}
            className={`loupe-grid ${showDiff ? 'loupe-grid-diff' : ''}`}
          >
            {/* Left: Keeper */}
            <section className="media-pane" aria-label="Keeper image">
              <div
                ref={viewportRef}
                className={`loupe-viewport ${zoom > 1 ? 'is-zoomed' : ''} ${isDragging ? 'is-dragging' : ''}`}
                onPointerDown={handlePointerDown}
                onPointerMove={handlePointerMove}
                onPointerUp={handlePointerUp}
                onPointerCancel={handlePointerUp}
              >
                {leftStatus === 'error' ? (
                  <div className="media-fallback">Unable to load preview</div>
                ) : (
                  <img
                    ref={leftImgRef}
                    src={getMediaImageUrl(keeper.path, 1280)}
                    alt={`Keeper: ${keeper.name}`}
                    className="loupe-media"
                    style={transformStyle}
                    draggable={false}
                    onLoad={() => setLeftStatus('ready')}
                    onError={() => setLeftStatus('error')}
                  />
                )}
                {leftStatus === 'loading' && (
                  <span className="media-loading-pill">Loading…</span>
                )}
              </div>
              <ImageMetaBar item={keeper} roleLabel="Keeper" />
            </section>

            {/* Right: Selected duplicate */}
            <section className="media-pane" aria-label="Duplicate image">
              <div
                className={`loupe-viewport ${zoom > 1 ? 'is-zoomed' : ''} ${isDragging ? 'is-dragging' : ''}`}
                onPointerDown={handlePointerDown}
                onPointerMove={handlePointerMove}
                onPointerUp={handlePointerUp}
                onPointerCancel={handlePointerUp}
              >
                {rightStatus === 'error' ? (
                  <div className="media-fallback">Unable to load preview</div>
                ) : (
                  <img
                    ref={rightImgRef}
                    src={getMediaImageUrl(rightItem.path, 1280)}
                    alt={`Duplicate: ${rightItem.name}`}
                    className="loupe-media"
                    style={transformStyle}
                    draggable={false}
                    onLoad={() => setRightStatus('ready')}
                    onError={() => setRightStatus('error')}
                  />
                )}
                {rightStatus === 'loading' && (
                  <span className="media-loading-pill">Loading…</span>
                )}
              </div>
              <ImageMetaBar item={rightItem} roleLabel="Duplicate" />
            </section>

            {/* Pixel Diff false-color map */}
            {showDiff && (
              <section className="media-pane" aria-label="Pixel difference map">
                <div
                  className={`loupe-viewport ${zoom > 1 ? 'is-zoomed' : ''} ${isDragging ? 'is-dragging' : ''}`}
                  onPointerDown={handlePointerDown}
                  onPointerMove={handlePointerMove}
                  onPointerUp={handlePointerUp}
                  onPointerCancel={handlePointerUp}
                >
                  {leftStatus === 'ready' && rightStatus === 'ready' ? (
                    <canvas
                      ref={diffCanvasRef}
                      className="loupe-media"
                      style={transformStyle}
                    />
                  ) : leftStatus === 'error' || rightStatus === 'error' ? (
                    <div className="media-fallback">Both previews are required for Pixel Diff</div>
                  ) : (
                    <span className="media-loading-pill">Computing diff…</span>
                  )}
                </div>
                <div className="media-meta-bar">
                  <div className="media-meta-head">
                    <span className="dsm-badge dsm-badge-accent">Pixel Diff (4.5×)</span>
                    {diffSummary && (
                      <span className="dsm-badge tabular">
                        {diffSummary.changedPct.toFixed(1)}% pixels differ · max Δ {diffSummary.maxDelta}
                      </span>
                    )}
                  </div>
                  <div className="media-meta-specs text-secondary">
                    Dark areas match. Cyan to magenta marks pixel differences. Drag or scroll anywhere to pan and zoom together.
                  </div>
                </div>
              </section>
            )}
          </div>
        </div>
      )}
    </dialog>
  );
};
