import React, { useCallback, useEffect, useId, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  Link2,
  Pause,
  Play,
  Shield,
  Volume2,
  VolumeX,
} from 'lucide-react';
import { DuplicateGroup, DuplicateItem } from '../types';
import { formatBytes, getMediaVideoUrl } from '../api/client';

interface DualVideoReviewerProps {
  group: DuplicateGroup | null;
  onClose: () => void;
}

export function formatMmSs(totalSeconds?: number): string {
  if (totalSeconds === undefined || !Number.isFinite(totalSeconds) || totalSeconds < 0) {
    return '—';
  }
  const rounded = Math.floor(totalSeconds);
  const hours = Math.floor(rounded / 3600);
  const mins = Math.floor((rounded % 3600) / 60);
  const secs = rounded % 60;
  if (hours > 0) {
    return `${hours}:${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
  }
  return `${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
}

function formatBitrate(item: DuplicateItem): string {
  const kbps = item.bitrate_kbps ?? item.bitrate;
  if (!kbps || kbps <= 0) return 'Bitrate —';
  if (kbps >= 1000) return `${(kbps / 1000).toFixed(1)} Mbps`;
  return `${kbps} kbps`;
}

function itemDurationSecs(item: DuplicateItem, loadedDuration?: number): number {
  if (loadedDuration && Number.isFinite(loadedDuration) && loadedDuration > 0) {
    return loadedDuration;
  }
  if (item.duration_secs && Number.isFinite(item.duration_secs) && item.duration_secs > 0) {
    return item.duration_secs;
  }
  if (item.duration_ms && item.duration_ms > 0) {
    return item.duration_ms / 1000;
  }
  return 0;
}

function VideoMetaBar({
  item,
  roleLabel,
  durationSecs,
  appliedOffsetSecs,
}: {
  item: DuplicateItem;
  roleLabel: string;
  durationSecs: number;
  appliedOffsetSecs: number;
}) {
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
        {appliedOffsetSecs > 0 && (
          <span className="dsm-badge dsm-badge-accent tabular">
            Starts at {formatMmSs(appliedOffsetSecs)}
          </span>
        )}
        {item.clip_offset_secs !== undefined && item.clip_offset_secs > 0 && (
          <span className="dsm-badge tabular">
            Offset {formatMmSs(item.clip_offset_secs)}
          </span>
        )}
        {item.corrupt && (
          <span
            className="dsm-badge dsm-badge-danger"
            title={item.defect_reason || 'Corrupt video file'}
          >
            <AlertTriangle size={11} strokeWidth={1.75} aria-hidden="true" />
            <span>Corrupt</span>
          </span>
        )}
      </div>

      <div className="media-meta-path mono" title={item.path}>
        {item.path}
      </div>

      <div className="media-meta-specs tabular">
        <span>{durationSecs > 0 ? formatMmSs(durationSecs) : 'Duration —'}</span>
        <span>·</span>
        <span>
          {item.width && item.height ? `${item.width}×${item.height}` : 'Resolution —'}
        </span>
        <span>·</span>
        <span>{item.codec || 'Codec —'}</span>
        <span>·</span>
        <span>{formatBitrate(item)}</span>
        <span>·</span>
        <span>{formatBytes(item.size)}</span>
      </div>
    </div>
  );
}

export const DualVideoReviewer: React.FC<DualVideoReviewerProps> = ({ group, onClose }) => {
  const titleId = useId();
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const closeBtnRef = useRef<HTMLButtonElement | null>(null);
  const backdropMouseDownRef = useRef(false);
  const leftVideoRef = useRef<HTMLVideoElement | null>(null);
  const rightVideoRef = useRef<HTMLVideoElement | null>(null);

  const initialAlignedRef = useRef(false);

  const keeper = useMemo(() => {
    if (!group || group.items.length === 0) return null;
    return group.items.find((i) => i.is_keeper) ?? group.items[0];
  }, [group]);

  const candidates = useMemo(() => {
    if (!group || !keeper) return [];
    return group.items.filter((i) => i.path !== keeper.path);
  }, [group, keeper]);

  const [selectedRightPath, setSelectedRightPath] = useState<string>('');
  const [playing, setPlaying] = useState(false);
  const [scrubberTime, setScrubberTime] = useState(0);
  const [leftLoadedDur, setLeftLoadedDur] = useState(0);
  const [rightLoadedDur, setRightLoadedDur] = useState(0);
  const [leftMuted, setLeftMuted] = useState(false);
  const [rightMuted, setRightMuted] = useState(true);
  const [leftError, setLeftError] = useState(false);
  const [rightError, setRightError] = useState(false);

  const rightItem = useMemo(() => {
    if (candidates.length === 0) return null;
    return candidates.find((c) => c.path === selectedRightPath) ?? candidates[0];
  }, [candidates, selectedRightPath]);

  const leftDuration = useMemo(
    () => (keeper ? itemDurationSecs(keeper, leftLoadedDur) : 0),
    [keeper, leftLoadedDur],
  );
  const rightDuration = useMemo(
    () => (rightItem ? itemDurationSecs(rightItem, rightLoadedDur) : 0),
    [rightItem, rightLoadedDur],
  );

  const offsetSecs = useMemo(() => {
    if (!group || !keeper || !rightItem) return 0;
    const itemOffset = rightItem.clip_offset_secs ?? keeper.clip_offset_secs;
    let raw = itemOffset ?? 0;
    if (itemOffset === undefined && group.clip_offset_secs && group.clip_offset_secs > 0) {
      if (
        leftDuration > 0 &&
        rightDuration > 0 &&
        Math.abs(leftDuration - rightDuration) > Math.max(2, Math.min(leftDuration, rightDuration) * 0.05)
      ) {
        raw = group.clip_offset_secs;
      }
    }
    return Number.isFinite(raw) && raw > 0 ? raw : 0;
  }, [group, keeper, rightItem, leftDuration, rightDuration]);

  // Offset applies to whichever video is longer so both start at the matching scene.
  const { leftBaseOffset, rightBaseOffset } = useMemo(() => {
    if (offsetSecs <= 0) return { leftBaseOffset: 0, rightBaseOffset: 0 };
    if (leftDuration >= rightDuration) {
      return { leftBaseOffset: offsetSecs, rightBaseOffset: 0 };
    }
    return { leftBaseOffset: 0, rightBaseOffset: offsetSecs };
  }, [offsetSecs, leftDuration, rightDuration]);

  const sharedDuration = useMemo(() => {
    const leftAvail = Math.max(0, leftDuration - leftBaseOffset);
    const rightAvail = Math.max(0, rightDuration - rightBaseOffset);
    if (leftAvail > 0 && rightAvail > 0) return Math.min(leftAvail, rightAvail);
    return Math.max(leftAvail, rightAvail);
  }, [leftDuration, rightDuration, leftBaseOffset, rightBaseOffset]);

  const cleanupStreams = useCallback(() => {
    setPlaying(false);
    for (const ref of [leftVideoRef, rightVideoRef]) {
      const el = ref.current;
      if (!el) continue;
      el.pause();
      el.removeAttribute('src');
      el.load();
    }
  }, []);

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
      cleanupStreams();
      if (dialog.open) {
        dialog.close();
      }
    }
  }, [group, cleanupStreams]);

  // Reset state when switching groups or right-hand video
  useEffect(() => {
    setSelectedRightPath(candidates[0]?.path ?? '');
  }, [group?.id, candidates]);

  useEffect(() => {
    setPlaying(false);
    setScrubberTime(0);
    setLeftLoadedDur(0);
    setRightLoadedDur(0);
    setLeftError(false);
    setRightError(false);
    initialAlignedRef.current = false;
  }, [keeper?.path, rightItem?.path]);

  // Capture video element refs so cleanup always stops active streams on unmount or source switch
  useEffect(() => {
    const leftEl = leftVideoRef.current;
    const rightEl = rightVideoRef.current;
    return () => {
      for (const el of [leftEl, rightEl]) {
        if (!el) continue;
        el.pause();
        el.removeAttribute('src');
        el.load();
      }
    };
  }, [group, keeper?.path, rightItem?.path]);

  // Wait until both videos have loaded metadata before performing initial alignment seek
  useEffect(() => {
    if (initialAlignedRef.current) return;
    if (leftLoadedDur <= 0 || rightLoadedDur <= 0) return;
    const left = leftVideoRef.current;
    const right = rightVideoRef.current;
    if (!left || !right) return;

    initialAlignedRef.current = true;
    if (leftBaseOffset > 0 && left.duration > leftBaseOffset) {
      left.currentTime = leftBaseOffset;
    }
    if (rightBaseOffset > 0 && right.duration > rightBaseOffset) {
      right.currentTime = rightBaseOffset;
    }
  }, [leftLoadedDur, rightLoadedDur, leftBaseOffset, rightBaseOffset]);

  const seekBothToRelative = useCallback(
    (relTime: number) => {
      const clamped = Math.max(0, sharedDuration > 0 ? Math.min(relTime, sharedDuration) : relTime);
      if (leftVideoRef.current) {
        leftVideoRef.current.currentTime = leftBaseOffset + clamped;
      }
      if (rightVideoRef.current) {
        rightVideoRef.current.currentTime = rightBaseOffset + clamped;
      }
      setScrubberTime(clamped);
    },
    [leftBaseOffset, rightBaseOffset, sharedDuration],
  );

  const handleTogglePlay = async () => {
    const left = leftVideoRef.current;
    const right = rightVideoRef.current;
    if (!left || !right) return;

    if (playing) {
      left.pause();
      right.pause();
      setPlaying(false);
      return;
    }

    // Re-align before resuming if drift grew while paused/seeking
    const rel = Math.max(0, left.currentTime - leftBaseOffset);
    if (Math.abs(right.currentTime - (rightBaseOffset + rel)) > 0.25) {
      right.currentTime = rightBaseOffset + rel;
    }

    try {
      await Promise.all([left.play(), right.play()]);
      setPlaying(true);
    } catch {
      left.pause();
      right.pause();
      setPlaying(false);
    }
  };

  const handleLeftTimeUpdate = () => {
    const left = leftVideoRef.current;
    const right = rightVideoRef.current;
    if (!left) return;
    const rel = Math.max(0, left.currentTime - leftBaseOffset);
    setScrubberTime(rel);

    if (playing && right && !right.seeking) {
      const expectedRight = rightBaseOffset + rel;
      if (Math.abs(right.currentTime - expectedRight) > 0.3) {
        right.currentTime = expectedRight;
      }
    }

    if (playing && sharedDuration > 0 && rel >= sharedDuration - 0.05) {
      left.pause();
      right?.pause();
      setPlaying(false);
    }
  };

  const handleLeftLoadedMetadata = () => {
    const left = leftVideoRef.current;
    if (!left) return;
    if (Number.isFinite(left.duration) && left.duration > 0) {
      setLeftLoadedDur(left.duration);
    }
  };

  const handleRightLoadedMetadata = () => {
    const right = rightVideoRef.current;
    if (!right) return;
    if (Number.isFinite(right.duration) && right.duration > 0) {
      setRightLoadedDur(right.duration);
    }
  };

  const handleAlignOffset = () => {
    seekBothToRelative(0);
  };

  const handleDialogClose = () => {
    cleanupStreams();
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
            Dual Video Reviewer
          </h1>
          {group?.similarity_pct !== undefined && (
            <span className="dsm-badge dsm-badge-accent tabular">
              {group.similarity_pct.toFixed(1)}% match
            </span>
          )}
          {offsetSecs > 0 && (
            <span className="dsm-badge dsm-badge-accent tabular">
              Sub-clip offset {formatMmSs(offsetSecs)}
            </span>
          )}
        </div>

        <div className="media-dialog-toolbar">
          {candidates.length > 1 && rightItem && (
            <label className="keep-rule-field">
              <span className="tb-label">Compare</span>
              <select
                className="dsm-select dsm-select-sm"
                aria-label="Select duplicate video to compare"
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

          <form method="dialog">
            <button ref={closeBtnRef} type="submit" className="dsm-btn dsm-btn-sm" autoFocus>
              Close
            </button>
          </form>
        </div>
      </div>

      {keeper && rightItem && (
        <div className="dsm-dialog-body media-dialog-body">
          <div className="video-compare-grid">
            {/* Left: Keeper */}
            <section className="media-pane" aria-label="Keeper video">
              <div className="video-stage">
                {leftError ? (
                  <div className="media-fallback">
                    Unable to play video in browser. Some containers/codecs (.mkv, .avi, .ts) are not supported by HTML5 video.
                  </div>
                ) : (
                  <video
                    ref={leftVideoRef}
                    src={getMediaVideoUrl(keeper.path)}
                    preload="metadata"
                    playsInline
                    muted={leftMuted}
                    className="video-player"
                    onLoadedMetadata={handleLeftLoadedMetadata}
                    onTimeUpdate={handleLeftTimeUpdate}
                    onError={(e) => {
                      if (!e.currentTarget.getAttribute('src')) return;
                      setLeftError(true);
                    }}
                  />
                )}
                {!leftError && leftLoadedDur === 0 && (
                  <span className="media-loading-pill">Loading video…</span>
                )}
                <button
                  type="button"
                  className="dsm-btn dsm-btn-sm video-mute-btn"
                  onClick={() => setLeftMuted((m) => !m)}
                  aria-label={leftMuted ? 'Unmute keeper video' : 'Mute keeper video'}
                  title={leftMuted ? 'Unmute' : 'Mute'}
                >
                  {leftMuted ? (
                    <VolumeX size={13} strokeWidth={1.75} aria-hidden="true" />
                  ) : (
                    <Volume2 size={13} strokeWidth={1.75} aria-hidden="true" />
                  )}
                </button>
              </div>
              <VideoMetaBar
                item={keeper}
                roleLabel="Keeper"
                durationSecs={leftDuration}
                appliedOffsetSecs={leftBaseOffset}
              />
            </section>

            {/* Right: Duplicate */}
            <section className="media-pane" aria-label="Duplicate video">
              <div className="video-stage">
                {rightError ? (
                  <div className="media-fallback">
                    Unable to play video in browser. Some containers/codecs (.mkv, .avi, .ts) are not supported by HTML5 video.
                  </div>
                ) : (
                  <video
                    ref={rightVideoRef}
                    src={getMediaVideoUrl(rightItem.path)}
                    preload="metadata"
                    playsInline
                    muted={rightMuted}
                    className="video-player"
                    onLoadedMetadata={handleRightLoadedMetadata}
                    onError={(e) => {
                      if (!e.currentTarget.getAttribute('src')) return;
                      setRightError(true);
                    }}
                  />
                )}
                {!rightError && rightLoadedDur === 0 && (
                  <span className="media-loading-pill">Loading video…</span>
                )}
                <button
                  type="button"
                  className="dsm-btn dsm-btn-sm video-mute-btn"
                  onClick={() => setRightMuted((m) => !m)}
                  aria-label={rightMuted ? 'Unmute duplicate video' : 'Mute duplicate video'}
                  title={rightMuted ? 'Unmute' : 'Mute'}
                >
                  {rightMuted ? (
                    <VolumeX size={13} strokeWidth={1.75} aria-hidden="true" />
                  ) : (
                    <Volume2 size={13} strokeWidth={1.75} aria-hidden="true" />
                  )}
                </button>
              </div>
              <VideoMetaBar
                item={rightItem}
                roleLabel="Duplicate"
                durationSecs={rightDuration}
                appliedOffsetSecs={rightBaseOffset}
              />
            </section>
          </div>

          <div className="video-sync-bar">
            <button
              type="button"
              className="dsm-btn dsm-btn-primary dsm-btn-sm"
              onClick={handleTogglePlay}
              disabled={leftError || rightError}
            >
              {playing ? (
                <>
                  <Pause size={13} strokeWidth={1.75} aria-hidden="true" />
                  <span>Pause</span>
                </>
              ) : (
                <>
                  <Play size={13} strokeWidth={1.75} aria-hidden="true" />
                  <span>Play</span>
                </>
              )}
            </button>

            <span className="tabular text-secondary video-time-readout">
              {formatMmSs(scrubberTime)} / {formatMmSs(sharedDuration)}
            </span>

            <input
              type="range"
              className="video-scrubber"
              aria-label="Synchronized video timeline"
              min={0}
              max={sharedDuration > 0 ? sharedDuration : 1}
              step={0.1}
              value={Math.min(scrubberTime, sharedDuration > 0 ? sharedDuration : 1)}
              disabled={sharedDuration <= 0 || leftError || rightError}
              onChange={(e) => seekBothToRelative(Number(e.target.value))}
            />

            <button
              type="button"
              className="dsm-btn dsm-btn-sm"
              onClick={handleAlignOffset}
              disabled={leftError || rightError}
              title={
                offsetSecs > 0
                  ? `Seek both players to matching scene (${formatMmSs(offsetSecs)})`
                  : 'Seek both players to 00:00'
              }
            >
              <Link2 size={13} strokeWidth={1.75} aria-hidden="true" />
              <span>{offsetSecs > 0 ? `Align Offset (${formatMmSs(offsetSecs)})` : 'Align Offset'}</span>
            </button>
          </div>
        </div>
      )}
    </dialog>
  );
};
