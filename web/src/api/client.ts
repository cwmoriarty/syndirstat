import {
  AppSettings,
  AuthStatus,
  BloatResponse,
  ComparisonResult,
  DedupeProgress,
  DuplicateReport,
  DuplicatesRequest,
  FileNode,
  JournalEntry,
  KeepPolicy,
  MediaCapabilities,
  RemediationOutcome,
  RemediationPlan,
  RemediationRequest,
  ScanProgress,
  ScanSchedule,
  ScanSnapshot,
  SnapshotSummary,
  VolumeInfo,
} from '../types';

export const AUTH_REQUIRED_EVENT = 'syndirstat:auth-required';

/** fetch wrapper: same-origin credentials, and a global signal when the access lock engages. */
async function api(input: string, init?: RequestInit): Promise<Response> {
  const res = await fetch(input, { credentials: 'same-origin', ...init });
  if (res.status === 401) {
    const body = await res.clone().json().catch(() => ({}));
    if (body?.error === 'auth_required') {
      window.dispatchEvent(new Event(AUTH_REQUIRED_EVENT));
      throw new Error('Sign in required');
    }
  }
  return res;
}

async function errorFrom(res: Response, fallback: string): Promise<Error> {
  const data = await res.json().catch(() => ({}));
  return new Error(data?.error || fallback);
}

function postJSON(url: string, body: unknown, signal?: AbortSignal): Promise<Response> {
  return api(url, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
    signal,
  });
}

/**
 * The server omits per-node paths to keep payloads small (they are fully derivable).
 * Rebuild them once, iteratively, so deep trees cannot overflow the call stack.
 */
export function hydrateSnapshot(snap: ScanSnapshot): ScanSnapshot {
  const root = snap.root;
  if (!root) return snap;
  root.path = snap.root_path;
  const stack: FileNode[] = [root];
  while (stack.length) {
    const node = stack.pop()!;
    const kids = node.children;
    if (!kids) continue;
    const prefix = node.path.endsWith('/') ? node.path : `${node.path}/`;
    for (let i = 0; i < kids.length; i++) {
      const child = kids[i];
      child.path = prefix + child.name;
      if (child.children) stack.push(child);
    }
  }
  return snap;
}

export async function fetchVolumes(): Promise<VolumeInfo[]> {
  const res = await api('/api/volumes');
  if (!res.ok) throw await errorFrom(res, 'Failed to load volumes');
  const data = await res.json();
  return data.volumes || [];
}

export async function startScan(
  path: string,
  options?: { skip_snapshots?: boolean; one_filesystem?: boolean },
): Promise<void> {
  const res = await postJSON('/api/scan', { path, ...options });
  if (!res.ok) throw await errorFrom(res, 'Failed to start scan');
}

export async function cancelScan(): Promise<void> {
  const res = await api('/api/scan/cancel', { method: 'POST' });
  if (!res.ok) throw await errorFrom(res, 'Failed to cancel scan');
}

export async function fetchLatestSnapshot(): Promise<ScanSnapshot> {
  const res = await api('/api/scan/latest');
  if (!res.ok) throw new Error('No scan result available');
  return hydrateSnapshot(await res.json());
}

export async function fetchHistory(limit = 100): Promise<SnapshotSummary[]> {
  const res = await api(`/api/history?limit=${limit}`);
  if (!res.ok) throw await errorFrom(res, 'Failed to load history');
  const data = await res.json();
  return data.snapshots || [];
}

export async function fetchSnapshotById(id: string): Promise<ScanSnapshot> {
  const res = await api(`/api/history/${encodeURIComponent(id)}`);
  if (!res.ok) throw await errorFrom(res, 'Snapshot not found');
  return hydrateSnapshot(await res.json());
}

export async function deleteSnapshot(id: string): Promise<void> {
  const res = await api(`/api/history/${encodeURIComponent(id)}`, { method: 'DELETE' });
  if (!res.ok) throw await errorFrom(res, 'Failed to delete snapshot');
}

export async function compareSnapshots(baseId: string, targetId: string): Promise<ComparisonResult> {
  const res = await postJSON('/api/history/compare', { base_id: baseId, target_id: targetId });
  if (!res.ok) throw await errorFrom(res, 'Comparison failed');
  return res.json();
}

export async function pruneHistory(retention_days?: number, max_snapshots?: number): Promise<number> {
  const res = await postJSON('/api/history/prune', { retention_days, max_snapshots });
  if (!res.ok) throw await errorFrom(res, 'Failed to prune snapshots');
  const data = await res.json();
  return data.deleted ?? 0;
}

export async function fetchSettings(): Promise<AppSettings> {
  const res = await api('/api/settings');
  if (!res.ok) throw await errorFrom(res, 'Failed to load settings');
  return res.json();
}

export async function saveSettings(settings: AppSettings): Promise<AppSettings> {
  const res = await postJSON('/api/settings', settings);
  if (!res.ok) throw await errorFrom(res, 'Failed to save settings');
  const data = await res.json();
  return data.settings || settings;
}

export async function fetchSchedules(): Promise<ScanSchedule[]> {
  const res = await api('/api/schedules');
  if (!res.ok) throw await errorFrom(res, 'Failed to load schedules');
  const data = await res.json();
  return data.schedules || [];
}

export async function saveSchedule(
  sched: Omit<ScanSchedule, 'id' | 'created_at'> & { id?: string },
): Promise<ScanSchedule> {
  const res = await postJSON('/api/schedules', sched);
  if (!res.ok) throw await errorFrom(res, 'Failed to save schedule');
  return (await res.json()).schedule;
}

export async function deleteSchedule(id: string): Promise<void> {
  const res = await api(`/api/schedules/${encodeURIComponent(id)}`, { method: 'DELETE' });
  if (!res.ok) throw await errorFrom(res, 'Failed to delete schedule');
}

export async function runScheduleNow(id: string): Promise<void> {
  const res = await api(`/api/schedules/${encodeURIComponent(id)}/run`, { method: 'POST' });
  if (!res.ok) throw await errorFrom(res, 'Failed to run schedule');
}

export async function fetchBloat(snapshotId?: string): Promise<BloatResponse> {
  const qs = snapshotId ? `?snapshot_id=${encodeURIComponent(snapshotId)}` : '';
  const res = await api(`/api/bloat${qs}`);
  if (!res.ok) throw await errorFrom(res, 'Failed to load DSM bloat report');
  return res.json();
}

export async function findDuplicates(params: DuplicatesRequest = {}): Promise<DuplicateReport> {
  const res = await postJSON('/api/duplicates', params);
  if (!res.ok) throw await errorFrom(res, 'Duplicate scan failed');
  return res.json();
}

export async function fetchMediaCapabilities(): Promise<MediaCapabilities> {
  const res = await api('/api/media/capabilities');
  if (!res.ok) throw await errorFrom(res, 'Failed to load media capabilities');
  return res.json();
}

export function getMediaImageUrl(path: string, maxDim?: number): string {
  const params = new URLSearchParams({ path });
  if (maxDim !== undefined) params.set('max_dim', String(maxDim));
  return `/api/media/image?${params.toString()}`;
}

export function getMediaVideoUrl(path: string): string {
  const params = new URLSearchParams({ path });
  return `/api/media/video?${params.toString()}`;
}

export function getMediaVideoStoryboardUrl(path: string, frames = 5): string {
  const params = new URLSearchParams({ path, frames: String(frames) });
  return `/api/media/video/storyboard?${params.toString()}`;
}

export function subscribeDedupeEvents(onProgress: (p: DedupeProgress) => void): () => void {
  const es = new EventSource('/api/duplicates/events', { withCredentials: true });
  es.onmessage = (event) => {
    try {
      onProgress(JSON.parse(event.data));
    } catch {
      // Ignore malformed SSE payload
    }
  };
  return () => es.close();
}

export async function cancelDedupe(): Promise<void> {
  const res = await api('/api/duplicates/cancel', { method: 'POST' });
  if (!res.ok) throw await errorFrom(res, 'Failed to stop duplicate scan');
}

export async function rankDuplicates(policy: KeepPolicy): Promise<DuplicateReport> {
  const res = await postJSON('/api/duplicates/rank', policy);
  if (!res.ok) throw await errorFrom(res, 'Failed to rank duplicates');
  return res.json();
}

export async function planRemediation(
  req: RemediationRequest,
  signal?: AbortSignal,
): Promise<RemediationPlan> {
  const res = await postJSON('/api/remediate/plan', { ...req, dry_run: true }, signal);
  if (!res.ok) throw await errorFrom(res, 'Failed to plan remediation');
  return res.json();
}

export async function executeRemediation(req: RemediationRequest): Promise<RemediationOutcome> {
  const res = await postJSON('/api/remediate/execute', req);
  if (!res.ok) throw await errorFrom(res, 'Failed to execute remediation');
  return res.json();
}

export async function fetchRemediationJournal(limit = 100): Promise<JournalEntry[]> {
  const res = await api(`/api/remediate/journal?limit=${limit}`);
  if (!res.ok) throw await errorFrom(res, 'Failed to load audit log');
  const data = await res.json();
  return data.entries || [];
}

export async function sendTestAlert(webhookUrl?: string): Promise<void> {
  const res = await postJSON('/api/alerts/test', { webhook_url: webhookUrl || '' });
  if (!res.ok) throw await errorFrom(res, 'Webhook test failed');
}

export async function fetchAuthStatus(): Promise<AuthStatus> {
  const res = await fetch('/api/auth/status', { credentials: 'same-origin' });
  if (!res.ok) return { enabled: false, authenticated: true };
  return res.json();
}

export async function login(password: string): Promise<void> {
  const res = await fetch('/api/auth/login', {
    method: 'POST',
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ password }),
  });
  if (!res.ok) throw await errorFrom(res, 'Sign in failed');
}

export async function logout(): Promise<void> {
  await fetch('/api/auth/logout', { method: 'POST', credentials: 'same-origin' });
}

export async function setAccessPassword(currentPassword: string, newPassword: string): Promise<boolean> {
  const res = await fetch('/api/auth/password', {
    method: 'POST',
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ current_password: currentPassword, new_password: newPassword }),
  });
  if (!res.ok) throw await errorFrom(res, 'Failed to update password');
  return Boolean((await res.json()).enabled);
}

export function getExportUrl(format: 'csv' | 'json', snapshotId?: string): string {
  const params = new URLSearchParams({ format });
  if (snapshotId) params.set('id', snapshotId);
  return `/api/export?${params.toString()}`;
}

export function subscribeScanEvents(onProgress: (p: ScanProgress) => void): () => void {
  const es = new EventSource('/api/scan/events', { withCredentials: true });
  es.onmessage = (event) => {
    try {
      onProgress(JSON.parse(event.data));
    } catch {
      // Ignore malformed SSE payload
    }
  };
  return () => es.close();
}

const BYTE_UNITS = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'];

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes === 0) return '0 B';
  const abs = Math.abs(bytes);
  const i = Math.min(BYTE_UNITS.length - 1, Math.floor(Math.log(abs) / Math.log(1024)));
  const val = abs / Math.pow(1024, i);
  const sign = bytes < 0 ? '-' : '';
  const formatted =
    i === 0 ? String(Math.round(val)) : val < 10 ? val.toFixed(2) : val < 100 ? val.toFixed(1) : String(Math.round(val));
  return `${sign}${formatted} ${BYTE_UNITS[i]}`;
}

export function formatDuration(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return '';
  if (seconds < 60) return `${Math.max(1, Math.round(seconds))}s`;
  if (seconds < 3600) return `${Math.round(seconds / 60)} min`;
  const h = Math.floor(seconds / 3600);
  const m = Math.round((seconds % 3600) / 60);
  return m ? `${h} h ${m} min` : `${h} h`;
}

export function findMatchingVolume(volumes: VolumeInfo[], path: string): VolumeInfo | undefined {
  if (!volumes.length) return undefined;
  const normalized = path.trim() || '/';
  let best: VolumeInfo | undefined;
  let bestLen = -1;
  for (const v of volumes) {
    const mp = v.mount_path;
    const isMatch = normalized === mp || mp === '/' || normalized.startsWith(mp.endsWith('/') ? mp : `${mp}/`);
    if (isMatch && mp.length > bestLen) {
      bestLen = mp.length;
      best = v;
    }
  }
  return best || volumes[0];
}

// Hoisted palette: getExtensionColor runs once per treemap tile, so it must not allocate.
const EXTENSION_COLORS: Record<string, string> = {
  '.mp4': '#d94885', '.mkv': '#e85d99', '.avi': '#cf3e7a', '.mov': '#e66ba0',
  '.wmv': '#d9484d', '.flv': '#d94885', '.m2ts': '#e66ba0', '.webm': '#c94c87',
  '.mp3': '#8f7ae6', '.flac': '#6e5bd4', '.wav': '#7c68dc', '.m4a': '#8f7ae6', '.aac': '#7c68dc',
  '.zip': '#2aa885', '.rar': '#3cb896', '.7z': '#269e8e', '.tar': '#2aa885',
  '.gz': '#3cb896', '.xz': '#2aa885', '.zst': '#2aa885', '.iso': '#208f75',
  '.vmdk': '#d46b48', '.qcow2': '#c45143', '.img': '#de7959', '.dmg': '#c45143',
  '.jpg': '#2b9eb3', '.jpeg': '#2b9eb3', '.png': '#4eb5c9', '.webp': '#38a7bd', '.heic': '#2b9eb3',
  '.pdf': '#d9a441', '.docx': '#dfb058', '.xlsx': '#cca138', '.txt': '#d4ae50', '.md': '#c9a653',
  '.go': '#2589ff', '.js': '#d9a441', '.ts': '#2b9eb3', '.tsx': '#2589ff', '.py': '#3cb896',
  '.html': '#d46b48', '.json': '#cca138', '.css': '#8f7ae6',
  '.db': '#6b7280', '.sqlite': '#8e96a3', '.log': '#767f8c',
  '[folder]': '#3c424d', '[no extension]': '#737882', '[aggregate]': '#4a4f57',
};
const hashedColorCache = new Map<string, string>();

export function getExtensionColor(ext?: string): string {
  const normalized = (ext || '').toLowerCase();
  const fixed = EXTENSION_COLORS[normalized];
  if (fixed) return fixed;
  let cached = hashedColorCache.get(normalized);
  if (!cached) {
    let h = 0;
    for (let i = 0; i < normalized.length; i++) {
      h = (h << 5) - h + normalized.charCodeAt(i);
      h |= 0;
    }
    cached = `hsl(${Math.abs(h) % 360}, 52%, 48%)`;
    hashedColorCache.set(normalized, cached);
  }
  return cached;
}

export type FileClass = 'Video' | 'Image' | 'Archive' | 'Audio' | 'DSM System' | 'Other';

const FILE_CLASS_COLORS: Record<FileClass, string> = {
  Video: '#d94885',
  Image: '#2b9eb3',
  Archive: '#2aa885',
  Audio: '#8f7ae6',
  'DSM System': '#d46b48',
  Other: '#6b7280',
};

const FILE_CLASS_BY_EXT: Record<string, FileClass> = {
  '.mp4': 'Video', '.mkv': 'Video', '.avi': 'Video', '.mov': 'Video', '.wmv': 'Video',
  '.flv': 'Video', '.m2ts': 'Video', '.webm': 'Video', '.mpg': 'Video', '.mpeg': 'Video',
  '.m4v': 'Video', '.ts': 'Video', '.vob': 'Video', '.3gp': 'Video',
  '.jpg': 'Image', '.jpeg': 'Image', '.png': 'Image', '.webp': 'Image', '.heic': 'Image',
  '.heif': 'Image', '.gif': 'Image', '.bmp': 'Image', '.tif': 'Image', '.tiff': 'Image',
  '.raw': 'Image', '.cr2': 'Image', '.nef': 'Image', '.arw': 'Image', '.dng': 'Image',
  '.svg': 'Image', '.avif': 'Image',
  '.zip': 'Archive', '.rar': 'Archive', '.7z': 'Archive', '.tar': 'Archive', '.gz': 'Archive',
  '.bz2': 'Archive', '.xz': 'Archive', '.zst': 'Archive', '.tgz': 'Archive', '.tbz2': 'Archive',
  '.iso': 'Archive', '.dmg': 'Archive', '.img': 'Archive', '.cab': 'Archive', '.deb': 'Archive',
  '.rpm': 'Archive', '.vmdk': 'Archive', '.qcow2': 'Archive',
  '.mp3': 'Audio', '.flac': 'Audio', '.wav': 'Audio', '.m4a': 'Audio', '.aac': 'Audio',
  '.ogg': 'Audio', '.opus': 'Audio', '.wma': 'Audio', '.aiff': 'Audio', '.alac': 'Audio',
};

function hasDsmSegment(path: string): boolean {
  const parts = path.split('/');
  for (let i = 0; i < parts.length; i++) {
    const seg = parts[i];
    if (!seg) continue;
    if (
      seg === '#recycle' ||
      seg === '#snapshot' ||
      seg === '@eaDir' ||
      seg === '@synologydrive' ||
      seg === '@docker' ||
      seg === '@sharesnap' ||
      seg.startsWith('@')
    ) {
      return true;
    }
  }
  return false;
}

export function getFileClass(node: Pick<FileNode, 'path' | 'ext' | 'is_recycle' | 'is_syno_meta'>): FileClass {
  if (node.is_recycle || node.is_syno_meta || hasDsmSegment(node.path)) {
    return 'DSM System';
  }
  const ext = (node.ext || '').toLowerCase();
  return FILE_CLASS_BY_EXT[ext] || 'Other';
}

export function getFileClassColor(node: Pick<FileNode, 'path' | 'ext' | 'is_recycle' | 'is_syno_meta'>): string {
  return FILE_CLASS_COLORS[getFileClass(node)];
}
