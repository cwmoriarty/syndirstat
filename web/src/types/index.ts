export interface SharedFolder {
  name: string;
  path: string;
  is_recycle: boolean;
}

export interface VolumeInfo {
  id: string;
  name: string;
  mount_path: string;
  total_bytes: number;
  used_bytes: number;
  free_bytes: number;
  percent_used: number;
  filesystem_type: string;
  is_synology: boolean;
  shares?: SharedFolder[];
}

export interface FileNode {
  name: string;
  path: string;
  is_dir: boolean;
  size: number;
  allocated?: number;
  mtime: number;
  ext?: string;
  files?: number;
  dirs?: number;
  children?: FileNode[];
  is_recycle?: boolean;
  is_syno_meta?: boolean;
  is_aggregate?: boolean;
  error?: string;
}

export interface ExtensionStat {
  ext: string;
  size: number;
  allocated: number;
  count: number;
  percentage: number;
}

export interface AccessError {
  path: string;
  error: string;
}

export interface BtrfsInfo {
  is_btrfs: boolean;
  mount_point?: string;
  mount_options?: string;
  compression?: string;
  subvolume?: string;
  unaccounted_gap?: number;
}

export type BloatCategory =
  | 'synology_drive'
  | 'recycle_bin'
  | 'syno_metadata'
  | 'docker'
  | 'snapshots';

export interface BloatEntry {
  category: BloatCategory;
  logical_bytes: number;
  allocated_bytes: number;
  file_count: number;
  paths: string[];
}

export interface BloatReport {
  entries: BloatEntry[];
  stale_bytes: number;
  stale_files: number;
  stale_access_days: number;
}

export interface PoolInfo {
  id: number;
  mount_path: string;
  fs_type: string;
  is_rotational: boolean;
}

export interface BloatResponse {
  snapshot_id: string;
  root_path: string;
  created_at: string;
  bloat_report: BloatReport;
  pools: PoolInfo[];
}

export interface ScanSnapshot {
  id: string;
  created_at: string;
  volume_path: string;
  root_path: string;
  total_bytes: number;
  total_allocated: number;
  total_files: number;
  total_dirs: number;
  duration_secs: number;
  recycle_bytes?: number;
  syno_meta_bytes?: number;
  hardlink_saved_bytes?: number;
  inaccessible_dirs?: number;
  access_errors?: AccessError[];
  root?: FileNode;
  extensions?: ExtensionStat[];
  volume_info?: VolumeInfo;
  btrfs_info?: BtrfsInfo;
  bloat_report?: BloatReport;
}

export interface ScanSchedule {
  id: string;
  path: string;
  frequency: 'hourly' | 'daily' | 'weekly';
  hour: number;
  minute: number;
  weekday: number;
  enabled: boolean;
  last_run_at?: string;
  next_run_at?: string;
  last_status?: string;
  last_error?: string;
  created_at: string;
  auto_dedupe_mode?: DedupeMode | null;
  dedupe_alert_gb?: number;
  last_dedupe_groups?: number | null;
  last_dedupe_reclaimable_bytes?: number | null;
  last_dedupe_at?: string | null;
  last_dedupe_note?: string;
}

export interface ShareSize {
  name: string;
  size: number;
  allocated: number;
}

export interface SnapshotSummary {
  id: string;
  created_at: string;
  volume_path: string;
  root_path: string;
  total_bytes: number;
  total_allocated: number;
  total_files: number;
  total_dirs: number;
  duration_secs: number;
  top_children?: ShareSize[];
}

export interface ScanProgress {
  active: boolean;
  current_path: string;
  scanned_files: number;
  scanned_dirs: number;
  scanned_bytes: number;
  elapsed_seconds: number;
  scan_rate: number;
  error?: string;
  has_result: boolean;
  snapshot_id?: string;
  estimated_bytes?: number;
}

export interface ChangedFile {
  path: string;
  name: string;
  ext: string;
  old_size: number;
  new_size: number;
  size_diff: number;
  old_mtime: number;
  new_mtime: number;
  change: 'created' | 'deleted' | 'modified';
}

export interface ChangedDirectory {
  path: string;
  old_size: number;
  new_size: number;
  size_diff: number;
  old_files: number;
  new_files: number;
}

export interface ComparisonResult {
  base_snapshot_id: string;
  base_created_at: string;
  target_snapshot_id: string;
  target_created_at: string;
  path: string;
  net_bytes_diff: number;
  net_files_diff: number;
  created_count?: number;
  deleted_count?: number;
  modified_count?: number;
  growing_count?: number;
  shrinking_count?: number;
  created_files: ChangedFile[];
  deleted_files: ChangedFile[];
  modified_files: ChangedFile[];
  growing_directories: ChangedDirectory[];
  shrinking_directories: ChangedDirectory[];
}

export type HashAlgo = 'blake3' | 'xxh3' | 'sha256';
export type TimePref = 'oldest' | 'newest';
export type DedupeMode = 'exact' | 'image' | 'video' | 'archive';
export type DedupeGroupKind = 'file' | 'folder' | 'archive_entry' | 'image' | 'video';
export type RemediationAction = 'recycle' | 'reflink' | 'hardlink' | 'delete';
export type ImageHashType = 'p_hash' | 'd_hash' | 'w_hash' | 'haar' | 'cnn';
export type HwAccelMode = 'auto' | 'vaapi' | 'qsv' | 'none';
export type ArchiveMode = 'whole_only' | 'header_crc_xray' | 'deep_stream';

export interface KeepPolicy {
  preferred_roots: string[];
  protected_roots: string[];
  time_pref: TimePref;
  prefer_clean_paths: boolean;
}

export interface ExactDedupeParams {
  snapshot_id?: string;
  scope_path?: string;
  min_size?: number;
  min_size_bytes?: number;
  hash_algo?: HashAlgo;
  ignore_eadir?: boolean;
  include_recycle?: boolean;
  detect_shared_extents?: boolean;
  xattr_cache?: boolean;
  keep_policy?: KeepPolicy;
}

export interface ImageDedupeParams {
  scope_path?: string;
  min_size?: number;
  hash_type?: ImageHashType;
  hash_bits?: number;
  similarity_pct?: number;
  flag_corrupt_jpeg?: boolean;
  ignore_eadir?: boolean;
  include_recycle?: boolean;
}

export interface VideoDedupeParams {
  scope_path?: string;
  min_size?: number;
  duration_tolerance_pct?: number;
  cut_ends?: boolean;
  enable_partial_clips?: boolean;
  min_clip_ratio_pct?: number;
  audio_sim_pct?: number;
  hwaccel?: HwAccelMode;
  ignore_eadir?: boolean;
  include_recycle?: boolean;
}

export interface ArchiveDedupeParams {
  scope_path?: string;
  min_size?: number;
  archive_mode?: ArchiveMode;
  nested_depth?: number;
  max_archive_ram_mb?: number;
  ignore_eadir?: boolean;
  include_recycle?: boolean;
}

export interface DuplicatesRequest extends ExactDedupeParams {
  mode?: DedupeMode;
  image_params?: ImageDedupeParams;
  video_params?: VideoDedupeParams;
  archive_params?: ArchiveDedupeParams;
}

export interface MediaCapabilities {
  ffmpeg_available: boolean;
  ffmpeg_path?: string;
  hwaccels: string[];
  vaapi: boolean;
  qsv: boolean;
  onnx_model_available: boolean;
  onnx_backend?: string;
}

export interface DuplicateItem {
  path: string;
  name: string;
  size: number;
  allocated: number;
  mtime: number;
  dev: number;
  ino: number;
  shared_extents: boolean;
  in_recycle: boolean;
  is_keeper: boolean;
  locked_keeper: boolean;
  virtual_archive_entry?: boolean;
  archive_container?: string;
  similarity_pct?: number;
  width?: number;
  height?: number;
  duration_ms?: number;
  duration_secs?: number;
  bitrate?: number;
  bitrate_kbps?: number;
  codec?: string;
  lossless?: boolean;
  exif_timestamp?: number;
  exif_fields?: number;
  corrupt?: boolean;
  defect_reason?: string;
  clip_offset_secs?: number;
}

export interface DuplicateGroup {
  id: string;
  kind: DedupeGroupKind;
  hash: string;
  size: number;
  reclaimable_bytes: number;
  physical_reclaimable_bytes: number;
  already_reflinked: boolean;
  items: DuplicateItem[];
  mode?: DedupeMode;
  similarity_pct?: number;
  clip_offset_secs?: number;
}

export interface DedupeProgress {
  stage: string;
  files_done: number;
  files_total: number;
  bytes_hashed: number;
  pool_mode: string;
  active: boolean;
  error?: string;
}

export interface DuplicateReport {
  snapshot_id: string;
  root_path: string;
  scope_path?: string;
  min_size_bytes: number;
  hash_algo: HashAlgo;
  mode?: DedupeMode;
  groups_count: number;
  folder_groups_count: number;
  file_groups_count: number;
  duplicate_files_count: number;
  reclaimable_bytes: number;
  physical_reclaimable_bytes: number;
  files_examined: number;
  files_hashed: number;
  duration_secs: number;
  groups: DuplicateGroup[];
  warnings?: string[];
}

export interface RemediationOp {
  group_id: string;
  keeper_path: string;
  target_paths: string[];
}

export interface RemediationRequest {
  action: RemediationAction;
  dry_run: boolean;
  confirm_permanent: boolean;
  create_recycle_if_missing: boolean;
  scan_root: string;
  operations: RemediationOp[];
}

export interface PlannedItem {
  group_id: string;
  keeper_path: string;
  target_path: string;
  dest_path?: string | null;
  eligible: boolean;
  reason?: string | null;
  apparent_bytes: number;
  physical_freed_bytes: number;
  pinned_bytes: number;
}

export interface RemediationPlan {
  action: RemediationAction;
  apparent_bytes: number;
  physical_freed_bytes: number;
  pinned_bytes: number;
  eligible_count: number;
  warnings: string[];
  items: PlannedItem[];
}

export interface ItemOutcome {
  group_id: string;
  keeper_path: string;
  target_path: string;
  dest_path?: string | null;
  succeeded: boolean;
  skipped: boolean;
  apparent_bytes: number;
  physical_freed_bytes: number;
  error?: string | null;
}

export interface RemediationOutcome {
  dry_run: boolean;
  succeeded: number;
  failed: number;
  apparent_bytes: number;
  physical_freed_bytes: number;
  results: ItemOutcome[];
}

export interface JournalEntry {
  id?: number | null;
  created_at: string;
  action: string;
  dry_run: boolean;
  group_id: string;
  keeper_path: string;
  target_path: string;
  dest_path?: string | null;
  logical_bytes: number;
  physical_freed_bytes: number;
  status: string;
  error?: string | null;
}

export interface AlertConfig {
  webhook_url?: string;
  volume_percent_threshold: number;
  growth_gb_threshold: number;
}

export type TreemapColorBy = 'extension' | 'folder' | 'depth' | 'class';

export interface AppSettings {
  retention_days: number;
  max_snapshots: number;
  theme: 'dark' | 'light';
  treemap_shading: 'cushion' | 'flat';
  treemap_color_by: TreemapColorBy;
  min_rect_size: number;
  skip_snapshots: boolean;
  one_filesystem: boolean;
  scan_dsm_internals?: boolean;
  stale_access_days?: number;
  exclude_patterns?: string[];
  alerts?: AlertConfig;
}

export type ViewTab =
  | 'overview'
  | 'treemap'
  | 'directories'
  | 'files'
  | 'duplicates'
  | 'filetypes'
  | 'history'
  | 'settings';

export interface AuthStatus {
  enabled: boolean;
  authenticated: boolean;
}
