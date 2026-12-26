use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
#[cfg(feature = "onnx")]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use image::imageops::FilterType;
use image::{DynamicImage, RgbImage};
#[cfg(feature = "onnx")]
use tract_onnx::prelude::*;

use crate::db::Database;
use crate::dedupe::{
    ExpectedFileMeta, FileEntry, ReadFailure, collect_matching_files, compare_file_preference,
    fstat_matches, inspect_cached_extent, verify_file_lstat,
};
use crate::io_sched::{Cancelled, IoScheduler, ScheduledFile};
use crate::models::{
    DedupeGroupKind, DedupeMode, DedupeProgress, DuplicateGroup, DuplicateItem, DuplicateReport,
    HashAlgo, ImageDedupeParams, ImageHashType, MediaSignatureRow, ScanSnapshot,
};
use crate::platform::{ExtentSummary, PlatformOps};
use crate::remediate::{KeepPolicy, apply_keep_policy};
use crate::volumes::lexical_clean;

const DB_BATCH_SIZE: usize = 250;
const MAX_IMAGE_READ_BYTES: u64 = 512 * 1024 * 1024;
const THUMB_SIZE: usize = 32;
const THUMB_BYTES: usize = THUMB_SIZE * THUMB_SIZE;
const HAAR_TOP_COEFFS: usize = 40;
const CNN_DIM: usize = 128;
#[cfg(feature = "onnx")]
const ONNX_INPUT_SIZE: u32 = 224;
#[cfg(feature = "onnx")]
const IMAGENET_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
#[cfg(feature = "onnx")]
const IMAGENET_STD: [f32; 3] = [0.229, 0.224, 0.225];
const SIG_BLOB_MAGIC: &[u8; 4] = b"SDSI";
const SIG_BLOB_VERSION: u8 = 1;

#[cfg(feature = "onnx")]
struct OnnxEmbedder {
    runnable: Arc<TypedRunnableModel>,
    output_dim: usize,
}

#[cfg(feature = "onnx")]
impl OnnxEmbedder {
    fn load(path: &Path) -> Option<Self> {
        let model = tract_onnx::onnx()
            .model_for_path(path)
            .ok()?
            .with_input_fact(0, f32::fact([1, 3, 224, 224]).into())
            .ok()?
            .into_optimized()
            .ok()?;
        let output_dim = model
            .output_fact(0)
            .ok()?
            .shape
            .as_concrete()?
            .iter()
            .product::<usize>();
        if output_dim == 0 {
            return None;
        }
        let runnable = model.into_runnable().ok()?;
        Some(Self {
            runnable,
            output_dim,
        })
    }

    fn embed(&self, img: &DynamicImage) -> Option<Vec<f32>> {
        let side = ONNX_INPUT_SIZE as usize;
        let plane_len = side * side;
        let rgb = img
            .resize_exact(ONNX_INPUT_SIZE, ONNX_INPUT_SIZE, FilterType::Triangle)
            .to_rgb8();
        let raw = rgb.as_raw();
        let mut nchw = vec![0.0f32; 3 * plane_len];
        for idx in 0..plane_len {
            let base = idx * 3;
            for ch in 0..3 {
                let px = f32::from(raw[base + ch]) / 255.0;
                nchw[ch * plane_len + idx] = (px - IMAGENET_MEAN[ch]) / IMAGENET_STD[ch];
            }
        }
        let tensor = tract_ndarray::Array4::from_shape_vec((1, 3, side, side), nchw)
            .ok()?
            .into_tensor();
        let outputs = self.runnable.run(tvec!(tensor.into())).ok()?;
        let slice = outputs
            .first()?
            .try_as_plain_ram()
            .ok()?
            .as_slice::<f32>()
            .ok()?;
        let mut vec = slice.to_vec();
        let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
        if !norm.is_finite() || norm <= 1e-12 {
            return None;
        }
        for v in &mut vec {
            *v /= norm;
        }
        Some(vec)
    }
}

#[cfg(feature = "onnx")]
type CachedOnnxRunner = Option<(PathBuf, Arc<OnnxEmbedder>)>;

#[cfg(feature = "onnx")]
static ONNX_RUNNER: OnceLock<Mutex<CachedOnnxRunner>> = OnceLock::new();

#[cfg(feature = "onnx")]
fn get_onnx_embedder() -> Option<Arc<OnnxEmbedder>> {
    let model_path = crate::video_dedupe::probe_onnx_model_path()?;
    let cache = ONNX_RUNNER.get_or_init(|| Mutex::new(None));
    let mut guard = cache.lock().expect("onnx embedder cache mutex poisoned");
    if let Some((cached_path, embedder)) = guard.as_ref()
        && *cached_path == model_path
    {
        return Some(Arc::clone(embedder));
    }
    let embedder = Arc::new(OnnxEmbedder::load(&model_path)?);
    *guard = Some((model_path, Arc::clone(&embedder)));
    Some(embedder)
}

#[cfg(not(feature = "onnx"))]
struct OnnxEmbedder {
    output_dim: usize,
}

#[cfg(not(feature = "onnx"))]
impl OnnxEmbedder {
    fn embed(&self, _img: &DynamicImage) -> Option<Vec<f32>> {
        None
    }
}

#[cfg(not(feature = "onnx"))]
fn get_onnx_embedder() -> Option<Arc<OnnxEmbedder>> {
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageCodecKind {
    Jpeg,
    Png,
    Webp,
    Gif,
    Bmp,
    Tiff,
    Ico,
}

impl ImageCodecKind {
    fn from_name_bytes(name_bytes: &[u8]) -> Option<Self> {
        let dot = name_bytes.iter().rposition(|&b| b == b'.')?;
        let ext = std::str::from_utf8(&name_bytes[dot + 1..]).ok()?;
        Self::from_ext_str(ext)
    }

    fn from_ext_str(ext: &str) -> Option<Self> {
        if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
            Some(Self::Jpeg)
        } else if ext.eq_ignore_ascii_case("png") {
            Some(Self::Png)
        } else if ext.eq_ignore_ascii_case("webp") {
            Some(Self::Webp)
        } else if ext.eq_ignore_ascii_case("gif") {
            Some(Self::Gif)
        } else if ext.eq_ignore_ascii_case("bmp") {
            Some(Self::Bmp)
        } else if ext.eq_ignore_ascii_case("tif") || ext.eq_ignore_ascii_case("tiff") {
            Some(Self::Tiff)
        } else if ext.eq_ignore_ascii_case("ico") {
            Some(Self::Ico)
        } else {
            None
        }
    }

    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        Self::from_ext_str(ext)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Gif => "gif",
            Self::Bmp => "bmp",
            Self::Tiff => "tiff",
            Self::Ico => "ico",
        }
    }

    fn is_lossless_by_format(self, bytes: Option<&[u8]>) -> bool {
        match self {
            Self::Png | Self::Tiff | Self::Bmp => true,
            Self::Webp => bytes.is_some_and(is_webp_lossless),
            Self::Jpeg | Self::Gif | Self::Ico => false,
        }
    }
}

fn is_webp_lossless(bytes: &[u8]) -> bool {
    if bytes.len() < 16 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let fourcc = &bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        if fourcc == b"VP8L" {
            return true;
        }
        if fourcc == b"VP8 " {
            return false;
        }
        let padded = chunk_len.saturating_add(chunk_len & 1);
        let next = pos.saturating_add(8).saturating_add(padded);
        if next <= pos {
            break;
        }
        pos = next;
    }
    false
}

/// 64-bit or 256-bit perceptual hash stored as 4 little-endian 64-bit words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitHash {
    pub bits: u16,
    pub words: [u64; 4],
}

impl BitHash {
    pub fn new(bits: u16) -> Self {
        Self {
            bits: if bits <= 64 { 64 } else { 256 },
            words: [0u64; 4],
        }
    }

    #[inline]
    pub fn set_bit(&mut self, idx: usize) {
        debug_assert!(idx < usize::from(self.bits));
        self.words[idx / 64] |= 1u64 << (idx % 64);
    }

    #[inline]
    pub fn hamming_distance(&self, other: &Self) -> u32 {
        let word_count = if self.bits <= 64 { 1 } else { 4 };
        let mut dist = 0u32;
        for i in 0..word_count {
            dist += (self.words[i] ^ other.words[i]).count_ones();
        }
        dist
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let word_count = if self.bits <= 64 { 1 } else { 4 };
        let mut out = Vec::with_capacity(word_count * 8);
        for w in &self.words[..word_count] {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(bits: u16, raw: &[u8]) -> Option<Self> {
        let word_count = if bits <= 64 { 1 } else { 4 };
        if raw.len() != word_count * 8 {
            return None;
        }
        let mut out = Self::new(bits);
        for (i, w) in out.words[..word_count].iter_mut().enumerate() {
            let start = i * 8;
            *w = u64::from_le_bytes(raw[start..start + 8].try_into().ok()?);
        }
        Some(out)
    }

    pub fn to_hex(&self) -> String {
        let word_count = if self.bits <= 64 { 1 } else { 4 };
        let mut out = String::with_capacity(word_count * 16);
        for w in &self.words[..word_count] {
            out.push_str(&format!("{w:016x}"));
        }
        out
    }
}

/// Top-40 YIQ 2D Haar wavelet signature (digiKam-style).
#[derive(Debug, Clone, PartialEq)]
pub struct HaarSignature {
    pub dc: [f32; 3],
    pub coeffs: [[(u16, i8); HAAR_TOP_COEFFS]; 3],
}

impl HaarSignature {
    /// Strict metric distance in `[0.0, 1.0]` suitable for `VpTree` triangle-inequality pruning.
    pub fn metric_distance(&self, other: &Self) -> f32 {
        let mut channel_dist_sum = 0.0f32;
        for ch in 0..3 {
            let matches = count_sorted_coeff_overlap(&self.coeffs[ch], &other.coeffs[ch]);
            let sym_diff_dist = 1.0 - (matches as f32 / HAAR_TOP_COEFFS as f32);
            channel_dist_sum += sym_diff_dist;
        }
        let coeff_dist = channel_dist_sum / 3.0;
        let dc_l1 = ((self.dc[0] - other.dc[0]).abs()
            + (self.dc[1] - other.dc[1]).abs()
            + (self.dc[2] - other.dc[2]).abs())
            / (3.0 * 255.0);
        let dc_dist = dc_l1.min(1.0);
        // Scaling a convex metric combination by 1/4 preserves metric axioms and aligns
        // threshold = (100 - similarity_pct)/100 with typical resized/recompressed recall.
        ((0.85 * coeff_dist + 0.15 * dc_dist) / 4.0).clamp(0.0, 1.0)
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + 3 * HAAR_TOP_COEFFS * 3);
        for d in self.dc {
            out.extend_from_slice(&d.to_le_bytes());
        }
        for ch in &self.coeffs {
            for &(idx, sign) in ch {
                out.extend_from_slice(&idx.to_le_bytes());
                out.push(sign as u8);
            }
        }
        out
    }

    fn from_bytes(raw: &[u8]) -> Option<Self> {
        let expected = 12 + 3 * HAAR_TOP_COEFFS * 3;
        if raw.len() != expected {
            return None;
        }
        let mut dc = [0.0f32; 3];
        for (i, slot) in dc.iter_mut().enumerate() {
            let off = i * 4;
            *slot = f32::from_le_bytes(raw[off..off + 4].try_into().ok()?);
        }
        let mut coeffs = [[(0u16, 0i8); HAAR_TOP_COEFFS]; 3];
        let mut pos = 12usize;
        for ch in &mut coeffs {
            for slot in ch.iter_mut() {
                let idx = u16::from_le_bytes([raw[pos], raw[pos + 1]]);
                let sign = raw[pos + 2] as i8;
                *slot = (idx, sign);
                pos += 3;
            }
        }
        Some(Self { dc, coeffs })
    }

    fn short_hex(&self) -> String {
        let mut h = blake3::Hasher::new();
        h.update(&self.to_bytes());
        h.finalize().to_hex()[..16].to_string()
    }
}

fn count_sorted_coeff_overlap(
    a: &[(u16, i8); HAAR_TOP_COEFFS],
    b: &[(u16, i8); HAAR_TOP_COEFFS],
) -> usize {
    let mut i = 0usize;
    let mut j = 0usize;
    let mut matches = 0usize;
    while i < a.len() && j < b.len() {
        let (ia, sa) = a[i];
        let (ib, sb) = b[j];
        if ia == ib {
            if sa == sb && sa != 0 {
                matches += 1;
            }
            i += 1;
            j += 1;
        } else if ia < ib {
            i += 1;
        } else {
            j += 1;
        }
    }
    matches
}

#[derive(Debug, Clone)]
enum ParsedSignature {
    Bit(BitHash),
    Haar(Box<HaarSignature>),
    Cnn(Vec<f32>),
}

impl ParsedSignature {
    fn short_hex(&self) -> String {
        match self {
            Self::Bit(b) => b.to_hex(),
            Self::Haar(h) => h.short_hex(),
            Self::Cnn(v) => {
                let mut hasher = blake3::Hasher::new();
                for f in v {
                    hasher.update(&f.to_le_bytes());
                }
                hasher.finalize().to_hex()[..16].to_string()
            }
        }
    }
}

fn encode_signature_blob(sig: &ParsedSignature, thumb: &[u8; THUMB_BYTES]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + 512 + THUMB_BYTES);
    out.extend_from_slice(SIG_BLOB_MAGIC);
    out.push(SIG_BLOB_VERSION);
    let kind_tag = match sig {
        ParsedSignature::Bit(_) => 1u8,
        ParsedSignature::Haar(_) => 2u8,
        ParsedSignature::Cnn(_) => 3u8,
    };
    out.push(kind_tag);
    let payload = match sig {
        ParsedSignature::Bit(b) => b.to_bytes(),
        ParsedSignature::Haar(h) => h.to_bytes(),
        ParsedSignature::Cnn(v) => {
            let mut bytes = Vec::with_capacity(v.len() * 4);
            for f in v {
                bytes.extend_from_slice(&f.to_le_bytes());
            }
            bytes
        }
    };
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(thumb);
    out
}

fn decode_signature_blob(
    blob: &[u8],
    hash_type: ImageHashType,
    hash_bits: u16,
    expected_cnn_dim: usize,
) -> Option<(ParsedSignature, [u8; THUMB_BYTES])> {
    if blob.len() < 10 + THUMB_BYTES || &blob[0..4] != SIG_BLOB_MAGIC || blob[4] != SIG_BLOB_VERSION
    {
        return None;
    }
    let kind_tag = blob[5];
    let payload_len = u32::from_le_bytes(blob[6..10].try_into().ok()?) as usize;
    if blob.len() != 10 + payload_len + THUMB_BYTES {
        return None;
    }
    let payload = &blob[10..10 + payload_len];
    let thumb_slice = &blob[10 + payload_len..];
    let thumb: [u8; THUMB_BYTES] = thumb_slice.try_into().ok()?;

    let sig = match (hash_type, kind_tag) {
        (ImageHashType::PHash | ImageHashType::DHash | ImageHashType::WHash, 1) => {
            ParsedSignature::Bit(BitHash::from_bytes(hash_bits, payload)?)
        }
        (ImageHashType::Haar, 2) => {
            ParsedSignature::Haar(Box::new(HaarSignature::from_bytes(payload)?))
        }
        (ImageHashType::Cnn, 3) => {
            if payload.len() != expected_cnn_dim * 4 {
                return None;
            }
            let (chunks, rem) = payload.as_chunks::<4>();
            if !rem.is_empty() {
                return None;
            }
            let vec = chunks.iter().map(|c| f32::from_le_bytes(*c)).collect();
            ParsedSignature::Cnn(vec)
        }
        _ => return None,
    };
    Some((sig, thumb))
}

/// BK-Tree for discrete Hamming-distance perceptual hashes.
/// Uses compact inline `Vec<(u32, usize)>` edge lists instead of per-node `HashMap`s
/// for lower memory footprint and faster L1-cache traversal.
pub struct BkTree {
    nodes: Vec<BkNode>,
}

struct BkNode {
    id: usize,
    hash: BitHash,
    children: Vec<(u32, usize)>,
}

impl Default for BkTree {
    fn default() -> Self {
        Self::new()
    }
}

impl BkTree {
    pub fn new() -> Self {
        Self { nodes: Vec::new() }
    }

    pub fn insert(&mut self, id: usize, hash: BitHash) {
        if self.nodes.is_empty() {
            self.nodes.push(BkNode {
                id,
                hash,
                children: Vec::new(),
            });
            return;
        }
        let mut cur = 0usize;
        loop {
            let d = self.nodes[cur].hash.hamming_distance(&hash);
            if let Some(&(_, next)) = self.nodes[cur].children.iter().find(|&&(ed, _)| ed == d) {
                cur = next;
            } else {
                let new_idx = self.nodes.len();
                self.nodes.push(BkNode {
                    id,
                    hash,
                    children: Vec::new(),
                });
                self.nodes[cur].children.push((d, new_idx));
                break;
            }
        }
    }

    pub fn query(&self, target: &BitHash, max_dist: u32) -> Vec<(usize, u32)> {
        let mut out = Vec::new();
        if self.nodes.is_empty() {
            return out;
        }
        let mut stack = vec![0usize];
        while let Some(idx) = stack.pop() {
            let node = &self.nodes[idx];
            let d = node.hash.hamming_distance(target);
            if d <= max_dist {
                out.push((node.id, d));
            }
            let min_child = d.saturating_sub(max_dist);
            let max_child = d.saturating_add(max_dist);
            for &(edge_d, child_idx) in &node.children {
                if edge_d >= min_child && edge_d <= max_child {
                    stack.push(child_idx);
                }
            }
        }
        out
    }
}

/// Vantage-Point Tree for continuous metric embeddings (`Cnn` Euclidean and `Haar` metric).
pub struct VpTree<T> {
    nodes: Vec<VpNode<T>>,
}

struct VpNode<T> {
    id: usize,
    point: T,
    threshold: f32,
    left: Option<usize>,
    right: Option<usize>,
}

impl<T: Clone> VpTree<T> {
    pub fn build<F>(mut items: Vec<(usize, T)>, dist_fn: &F) -> Self
    where
        F: Fn(&T, &T) -> f32,
    {
        let mut nodes = Vec::with_capacity(items.len());
        Self::build_recursive(&mut items, &mut nodes, dist_fn);
        Self { nodes }
    }

    fn build_recursive<F>(
        items: &mut [(usize, T)],
        nodes: &mut Vec<VpNode<T>>,
        dist_fn: &F,
    ) -> Option<usize>
    where
        F: Fn(&T, &T) -> f32,
    {
        if items.is_empty() {
            return None;
        }
        let node_idx = nodes.len();
        if items.len() == 1 {
            nodes.push(VpNode {
                id: items[0].0,
                point: items[0].1.clone(),
                threshold: 0.0,
                left: None,
                right: None,
            });
            return Some(node_idx);
        }

        // Deterministic median-ish pivot swap: pick middle element as vantage point.
        let pivot_src = items.len() / 2;
        items.swap(0, pivot_src);
        let (head, rest) = items.split_at_mut(1);
        let pivot_id = head[0].0;
        let pivot_point = head[0].1.clone();

        let mut distances: Vec<(usize, f32)> = rest
            .iter()
            .enumerate()
            .map(|(i, (_, p))| (i, dist_fn(&pivot_point, p)))
            .collect();
        let mid = distances.len() / 2;
        distances.select_nth_unstable_by(mid, |a, b| a.1.total_cmp(&b.1));
        let threshold = distances[mid].1;

        let mut reordered: Vec<(usize, T)> = Vec::with_capacity(rest.len());
        for (orig_idx, _) in &distances {
            reordered.push(rest[*orig_idx].clone());
        }
        rest.clone_from_slice(&reordered);

        nodes.push(VpNode {
            id: pivot_id,
            point: pivot_point,
            threshold,
            left: None,
            right: None,
        });

        let (left_slice, right_slice) = rest.split_at_mut(mid);
        let left = Self::build_recursive(left_slice, nodes, dist_fn);
        let right = Self::build_recursive(right_slice, nodes, dist_fn);
        nodes[node_idx].left = left;
        nodes[node_idx].right = right;
        Some(node_idx)
    }

    pub fn query<F>(&self, target: &T, max_dist: f32, dist_fn: &F) -> Vec<(usize, f32)>
    where
        F: Fn(&T, &T) -> f32,
    {
        let mut out = Vec::new();
        if self.nodes.is_empty() {
            return out;
        }
        let mut stack = vec![0usize];
        while let Some(idx) = stack.pop() {
            let node = &self.nodes[idx];
            let d = dist_fn(target, &node.point);
            if d <= max_dist {
                out.push((node.id, d));
            }
            if let Some(left) = node.left
                && d - max_dist <= node.threshold
            {
                stack.push(left);
            }
            if let Some(right) = node.right
                && d + max_dist >= node.threshold
            {
                stack.push(right);
            }
        }
        out
    }
}

struct UnionFind {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            rank: vec![0; n],
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        match self.rank[ra].cmp(&self.rank[rb]) {
            std::cmp::Ordering::Less => self.parent[ra] = rb,
            std::cmp::Ordering::Greater => self.parent[rb] = ra,
            std::cmp::Ordering::Equal => {
                self.parent[rb] = ra;
                self.rank[ra] = self.rank[ra].saturating_add(1);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ProcessedImage {
    file: FileEntry,
    codec: ImageCodecKind,
    width: Option<u32>,
    height: Option<u32>,
    lossless: bool,
    exif_fields: u16,
    exif_timestamp: Option<i64>,
    corrupt: bool,
    corrupt_reason: Option<String>,
    signature: Option<ParsedSignature>,
    thumb: Option<[u8; THUMB_BYTES]>,
}

#[derive(Debug, Default)]
struct ExifInfo {
    orientation: u16,
    fields_count: u16,
    timestamp: Option<i64>,
}

/// Runs Tier 2 perceptual image duplicate detection & defect guard over a scanned snapshot.
pub fn find_image_duplicates(
    cancel: &AtomicBool,
    snap: &ScanSnapshot,
    params: &ImageDedupeParams,
    db: Option<&Database>,
    platform: &dyn PlatformOps,
    on_progress: impl Fn(DedupeProgress) + Send + Sync,
) -> Result<DuplicateReport, String> {
    let started = Instant::now();
    let effective_bits = params.effective_hash_bits();
    let effective_sim = params.effective_similarity_pct();
    let onnx_embedder = if params.hash_type == ImageHashType::Cnn {
        get_onnx_embedder()
    } else {
        None
    };
    let db_hash_type = if params.hash_type == ImageHashType::Cnn && onnx_embedder.is_some() {
        "cnn_onnx"
    } else {
        params.hash_type.as_str()
    };
    let expected_cnn_dim = onnx_embedder.as_ref().map_or(CNN_DIM, |e| e.output_dim);

    let mut report = DuplicateReport {
        snapshot_id: snap.id.clone(),
        root_path: snap.root_path.clone(),
        scope_path: params.scope_path.clone(),
        min_size_bytes: params.min_size,
        hash_algo: HashAlgo::Blake3,
        mode: DedupeMode::Image,
        ..Default::default()
    };

    if check_cancelled(cancel, "filtering", 0, 0, 0, "", &on_progress) {
        return Err("image deduplication cancelled".to_string());
    }

    on_progress(DedupeProgress {
        stage: "filtering".to_string(),
        active: true,
        ..Default::default()
    });

    if snap.tree.is_empty() {
        on_progress(DedupeProgress {
            stage: "complete".to_string(),
            active: false,
            ..Default::default()
        });
        return Ok(report);
    }

    let scan_root = lexical_clean(Path::new(&snap.root_path));
    let min_size = params.min_size;
    let (examined, scoped_files) = collect_matching_files(
        &snap.tree,
        &scan_root,
        params.scope_path.as_deref(),
        params.ignore_eadir,
        params.include_recycle,
        |name_bytes, size| {
            size >= min_size
                && size > 0
                && size <= MAX_IMAGE_READ_BYTES
                && ImageCodecKind::from_name_bytes(name_bytes).is_some()
        },
    );
    report.files_examined = examined;

    let mut candidate_images: Vec<(FileEntry, ImageCodecKind)> = Vec::new();
    for mut f in scoped_files {
        if check_cancelled(cancel, "filtering", 0, 0, 0, "", &on_progress) {
            return Err("image deduplication cancelled".to_string());
        }
        if path_has_syno_resource(&f.path) {
            continue;
        }
        let Some(codec) = ImageCodecKind::from_path(&f.path) else {
            continue;
        };
        if f.scan_size < params.min_size || f.scan_size == 0 || f.scan_size > MAX_IMAGE_READ_BYTES {
            continue;
        }
        if !verify_file_lstat(&mut f) {
            continue;
        }
        candidate_images.push((f, codec));
    }

    // Collapse hardlink siblings by (dev, ino) so each underlying inode is read once.
    let mut by_inode: HashMap<(u64, u64), Vec<(FileEntry, ImageCodecKind)>> = HashMap::new();
    let mut inode_allocated: HashMap<(u64, u64), u64> = HashMap::new();
    for (f, codec) in candidate_images {
        let key = (f.lstat_dev, f.lstat_ino);
        inode_allocated
            .entry(key)
            .and_modify(|a| *a = (*a).max(f.allocated))
            .or_insert(f.allocated);
        by_inode.entry(key).or_default().push((f, codec));
    }

    let mut unique_images: Vec<(FileEntry, ImageCodecKind)> = Vec::with_capacity(by_inode.len());
    for (_, mut members) in by_inode {
        members.sort_by(|a, b| compare_file_preference(&a.0, &b.0));
        unique_images.push(members.into_iter().next().expect("non-empty group"));
    }

    on_progress(DedupeProgress {
        stage: "inspecting".to_string(),
        files_total: unique_images.len() as u64,
        active: true,
        ..Default::default()
    });

    let skip_ssim = params.hash_type == ImageHashType::Cnn && onnx_embedder.is_some();
    let mut processed: Vec<ProcessedImage> = Vec::with_capacity(unique_images.len());
    let mut uncached_items: Vec<(ScheduledFile, ExpectedFileMeta, FileEntry, ImageCodecKind)> =
        Vec::new();

    // Single-lock SQLite batch preload for warm-cache speed on large photo libraries.
    let mut cached_map: HashMap<String, MediaSignatureRow> = if let Some(database) = db {
        let owned_keys: Vec<(String, i64, u64)> = unique_images
            .iter()
            .map(|(f, _)| {
                (
                    f.path.to_string_lossy().into_owned(),
                    combine_mtime_ns(f.scan_mtime_sec, f.scan_mtime_nsec),
                    f.scan_size,
                )
            })
            .collect();
        let key_refs: Vec<(&str, i64, u64)> = owned_keys
            .iter()
            .map(|(p, m, s)| (p.as_str(), *m, *s))
            .collect();
        database
            .get_cached_media_signatures_batch(&key_refs, "image", db_hash_type, effective_bits)
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    for (f, codec) in unique_images {
        if check_cancelled(cancel, "inspecting", 0, 0, 0, "", &on_progress) {
            return Err("image deduplication cancelled".to_string());
        }
        let path_str = f.path.to_string_lossy();
        if let Some(cached) = cached_map.remove(path_str.as_ref())
            && !(params.flag_corrupt_jpeg
                && codec == ImageCodecKind::Jpeg
                && cached.corrupt_reason.is_none()
                && cached.corrupt)
        {
            if let Some((sig, thumb)) = decode_signature_blob(
                &cached.signature_blob,
                params.hash_type,
                effective_bits,
                expected_cnn_dim,
            ) {
                let lossless = if codec == ImageCodecKind::Webp {
                    // Preserve lossless status if needed; non-cached reads inspect header.
                    cached.codec.as_deref() == Some("webp_lossless")
                } else {
                    codec.is_lossless_by_format(None)
                };
                processed.push(ProcessedImage {
                    file: f,
                    codec,
                    width: cached.width,
                    height: cached.height,
                    lossless,
                    exif_fields: cached.exif_fields,
                    exif_timestamp: cached.exif_timestamp,
                    corrupt: cached.corrupt,
                    corrupt_reason: cached.corrupt_reason,
                    signature: Some(sig),
                    thumb: if skip_ssim { None } else { Some(thumb) },
                });
                continue;
            } else if cached.corrupt && cached.signature_blob.is_empty() {
                processed.push(ProcessedImage {
                    file: f,
                    codec,
                    width: cached.width,
                    height: cached.height,
                    lossless: false,
                    exif_fields: cached.exif_fields,
                    exif_timestamp: cached.exif_timestamp,
                    corrupt: true,
                    corrupt_reason: cached.corrupt_reason,
                    signature: None,
                    thumb: None,
                });
                continue;
            }
        }

        let sched = ScheduledFile {
            path: f.path.clone(),
            dev: f.lstat_dev,
            ino: f.lstat_ino,
            size: f.scan_size,
        };
        let meta = ExpectedFileMeta {
            node_id: f.node_id,
            size: f.scan_size,
            mtime_sec: f.scan_mtime_sec,
            mtime_nsec: f.scan_mtime_nsec,
        };
        uncached_items.push((sched, meta, f, codec));
    }

    let scheduler = IoScheduler::new(platform, cancel);
    let mut files_hashed = 0usize;
    let mut bytes_hashed = 0u64;
    let mut last_pool_mode = String::new();

    if !uncached_items.is_empty() {
        let sched_list: Vec<ScheduledFile> = uncached_items
            .iter()
            .map(|(s, _, _, _)| s.clone())
            .collect();
        let total = sched_list.len() as u64;
        let pool_mode = scheduler.classify_pool_mode(&sched_list);
        last_pool_mode = pool_mode.as_str().to_string();

        let by_path: HashMap<PathBuf, (ExpectedFileMeta, FileEntry, ImageCodecKind)> =
            uncached_items
                .into_iter()
                .map(|(s, m, f, c)| (s.path, (m, f, c)))
                .collect();

        on_progress(DedupeProgress {
            stage: "hashing".to_string(),
            files_done: 0,
            files_total: total,
            bytes_hashed: 0,
            pool_mode: last_pool_mode.clone(),
            active: true,
            error: String::new(),
        });

        let done_counter = AtomicUsize::new(0);
        let bytes_counter = AtomicU64::new(0);
        let hash_type = params.hash_type;
        let flag_corrupt_jpeg = params.flag_corrupt_jpeg;
        let onnx_ref = onnx_embedder.as_deref();

        let outcomes = scheduler
            .execute_reads(sched_list, |item, buf| {
                let (meta, file_entry, codec) = &by_path[&item.path];
                let res = read_and_fingerprint_image(
                    item,
                    meta,
                    file_entry,
                    *codec,
                    hash_type,
                    effective_bits,
                    flag_corrupt_jpeg,
                    onnx_ref,
                    cancel,
                    buf,
                );
                if let Ok(Some(_)) = &res {
                    bytes_counter.fetch_add(meta.size, Ordering::Relaxed);
                }
                let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                if done == total as usize || done.is_multiple_of(32) {
                    on_progress(DedupeProgress {
                        stage: "hashing".to_string(),
                        files_done: done as u64,
                        files_total: total,
                        bytes_hashed: bytes_counter.load(Ordering::Relaxed),
                        pool_mode: last_pool_mode.clone(),
                        active: true,
                        error: String::new(),
                    });
                }
                res
            })
            .map_err(|Cancelled| {
                emit_cancelled(
                    "hashing",
                    done_counter.load(Ordering::Relaxed) as u64,
                    total,
                    bytes_counter.load(Ordering::Relaxed),
                    &last_pool_mode,
                    &on_progress,
                );
                "image deduplication cancelled".to_string()
            })?;

        drop(by_path);
        bytes_hashed = bytes_counter.load(Ordering::Relaxed);
        let mut pending_db_rows: Vec<MediaSignatureRow> = Vec::new();

        for outcome in outcomes {
            match outcome {
                Ok(Some(mut proc_img)) => {
                    files_hashed += 1;
                    if let Some(database) = db {
                        let blob = match (&proc_img.signature, &proc_img.thumb) {
                            (Some(sig), Some(thumb)) => encode_signature_blob(sig, thumb),
                            _ => Vec::new(),
                        };
                        let codec_label =
                            if proc_img.codec == ImageCodecKind::Webp && proc_img.lossless {
                                "webp_lossless"
                            } else {
                                proc_img.codec.as_str()
                            };
                        pending_db_rows.push(MediaSignatureRow {
                            path: proc_img.file.path.to_string_lossy().into_owned(),
                            mtime_ns: combine_mtime_ns(
                                proc_img.file.scan_mtime_sec,
                                proc_img.file.scan_mtime_nsec,
                            ),
                            size: proc_img.file.scan_size,
                            kind: "image".to_string(),
                            hash_type: db_hash_type.to_string(),
                            hash_bits: effective_bits,
                            signature_blob: blob,
                            width: proc_img.width,
                            height: proc_img.height,
                            duration_ms: None,
                            codec: Some(codec_label.to_string()),
                            bitrate: None,
                            exif_fields: proc_img.exif_fields,
                            exif_timestamp: proc_img.exif_timestamp,
                            corrupt: proc_img.corrupt,
                            corrupt_reason: proc_img.corrupt_reason.clone(),
                        });
                        if pending_db_rows.len() >= DB_BATCH_SIZE {
                            let _ = database.put_cached_media_signatures(&pending_db_rows);
                            pending_db_rows.clear();
                        }
                    }
                    if skip_ssim {
                        proc_img.thumb = None;
                    }
                    processed.push(proc_img);
                }
                Ok(None) => {}
                Err(ReadFailure::Cancelled) => {
                    emit_cancelled(
                        "hashing",
                        done_counter.load(Ordering::Relaxed) as u64,
                        total,
                        bytes_hashed,
                        &last_pool_mode,
                        &on_progress,
                    );
                    return Err("image deduplication cancelled".to_string());
                }
                Err(ReadFailure::Mutated | ReadFailure::IoError) => {}
            }
        }
        if !pending_db_rows.is_empty()
            && let Some(database) = db
        {
            let _ = database.put_cached_media_signatures(&pending_db_rows);
        }
    }

    if check_cancelled(
        cancel,
        "matching",
        files_hashed as u64,
        files_hashed as u64,
        bytes_hashed,
        &last_pool_mode,
        &on_progress,
    ) {
        return Err("image deduplication cancelled".to_string());
    }

    on_progress(DedupeProgress {
        stage: "matching".to_string(),
        files_done: files_hashed as u64,
        files_total: files_hashed as u64,
        bytes_hashed,
        pool_mode: last_pool_mode.clone(),
        active: true,
        error: String::new(),
    });

    // Surface un-decodable corrupt files as warnings so scans never silently drop them or crash.
    for img in &processed {
        if img.corrupt && img.signature.is_none() {
            let reason = img
                .corrupt_reason
                .as_deref()
                .unwrap_or("unreadable corrupt image");
            report
                .warnings
                .push(format!("{}: {reason}", img.file.path.display()));
        }
    }

    // Match images that have computed signatures using BK-Tree / VPTree + secondary SSIM verification.
    let hashable_indices: Vec<usize> = processed
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.signature.as_ref().map(|_| i))
        .collect();

    let mut uf = UnionFind::new(processed.len());
    let mut pair_sims: HashMap<(usize, usize), f32> = HashMap::new();
    let min_ssim = min_ssim_for_threshold(effective_sim);

    match params.hash_type {
        ImageHashType::PHash | ImageHashType::DHash | ImageHashType::WHash => {
            let max_hamming =
                (((100.0 - effective_sim) / 100.0) * f32::from(effective_bits)).round() as u32;
            let mut tree = BkTree::new();
            for (step, &idx) in hashable_indices.iter().enumerate() {
                if step.is_multiple_of(256)
                    && check_cancelled(
                        cancel,
                        "matching",
                        files_hashed as u64,
                        files_hashed as u64,
                        bytes_hashed,
                        &last_pool_mode,
                        &on_progress,
                    )
                {
                    return Err("image deduplication cancelled".to_string());
                }
                if let Some(ParsedSignature::Bit(ref bh)) = processed[idx].signature {
                    let hits = tree.query(bh, max_hamming);
                    for (other_idx, dist) in hits {
                        if uf.find(idx) != uf.find(other_idx)
                            && verify_thumbnail_pair(
                                &processed[idx],
                                &processed[other_idx],
                                min_ssim,
                            )
                        {
                            let sim = (1.0 - (dist as f32 / f32::from(effective_bits))) * 100.0;
                            let key = ordered_pair(idx, other_idx);
                            pair_sims.insert(key, sim.clamp(0.0, 100.0));
                            uf.union(idx, other_idx);
                        }
                    }
                    tree.insert(idx, *bh);
                }
            }
        }
        ImageHashType::Haar => {
            let max_dist = ((100.0 - effective_sim) / 100.0).clamp(0.0, 1.0);
            let haar_indices: Vec<usize> = hashable_indices
                .iter()
                .copied()
                .filter(|&idx| matches!(processed[idx].signature, Some(ParsedSignature::Haar(_))))
                .collect();
            let vp_items: Vec<(usize, usize)> =
                haar_indices.iter().map(|&idx| (idx, idx)).collect();
            let haar_dist = |a: &usize, b: &usize| -> f32 {
                match (&processed[*a].signature, &processed[*b].signature) {
                    (Some(ParsedSignature::Haar(ha)), Some(ParsedSignature::Haar(hb))) => {
                        ha.metric_distance(hb)
                    }
                    _ => f32::INFINITY,
                }
            };
            let vp = VpTree::build(vp_items, &haar_dist);
            for (step, &idx) in haar_indices.iter().enumerate() {
                if step.is_multiple_of(128)
                    && check_cancelled(
                        cancel,
                        "matching",
                        files_hashed as u64,
                        files_hashed as u64,
                        bytes_hashed,
                        &last_pool_mode,
                        &on_progress,
                    )
                {
                    return Err("image deduplication cancelled".to_string());
                }
                let hits = vp.query(&idx, max_dist, &haar_dist);
                for (other_idx, dist) in hits {
                    if idx < other_idx
                        && uf.find(idx) != uf.find(other_idx)
                        && verify_thumbnail_pair(&processed[idx], &processed[other_idx], min_ssim)
                    {
                        let sim = ((1.0 - dist) * 100.0).clamp(0.0, 100.0);
                        pair_sims.insert((idx, other_idx), sim);
                        uf.union(idx, other_idx);
                    }
                }
            }
        }
        ImageHashType::Cnn => {
            let min_cos = (effective_sim / 100.0).clamp(0.0, 1.0);
            let cnn_indices: Vec<usize> = hashable_indices
                .iter()
                .copied()
                .filter(|&idx| matches!(processed[idx].signature, Some(ParsedSignature::Cnn(_))))
                .collect();

            // Pack unit-normalized embeddings into a flat contiguous matrix + 4-block Cauchy-Schwarz
            // upper-bound norms for zero-false-negative pruning and auto-vectorized FMA dot products.
            let n = cnn_indices.len();
            let dim = cnn_indices
                .first()
                .and_then(|&idx| match &processed[idx].signature {
                    Some(ParsedSignature::Cnn(v)) => Some(v.len()),
                    _ => None,
                })
                .unwrap_or(0);

            if n >= 2 && dim > 0 {
                let mut flat = Vec::with_capacity(n * dim);
                let mut block_norms = Vec::with_capacity(n);
                let mut valid_indices = Vec::with_capacity(n);
                for &idx in &cnn_indices {
                    if let Some(ParsedSignature::Cnn(ref v)) = processed[idx].signature
                        && v.len() == dim
                    {
                        valid_indices.push(idx);
                        flat.extend_from_slice(v);
                        block_norms.push(compute_4block_norms(v));
                    }
                }

                let vn = valid_indices.len();
                for i in 0..vn {
                    if i.is_multiple_of(64)
                        && check_cancelled(
                            cancel,
                            "matching",
                            files_hashed as u64,
                            files_hashed as u64,
                            bytes_hashed,
                            &last_pool_mode,
                            &on_progress,
                        )
                    {
                        return Err("image deduplication cancelled".to_string());
                    }
                    let idx_i = valid_indices[i];
                    let vec_i = &flat[i * dim..(i + 1) * dim];
                    let bn_i = block_norms[i];
                    for j in (i + 1)..vn {
                        let idx_j = valid_indices[j];
                        if uf.find(idx_i) == uf.find(idx_j) {
                            continue;
                        }
                        // Exact Cauchy-Schwarz upper bound across 4 quadrants:
                        // dot(a, b) <= sum_k ||a_k||_2 * ||b_k||_2.
                        let bn_j = block_norms[j];
                        let upper = bn_i[0] * bn_j[0]
                            + bn_i[1] * bn_j[1]
                            + bn_i[2] * bn_j[2]
                            + bn_i[3] * bn_j[3];
                        if upper + 1e-4 < min_cos {
                            continue;
                        }
                        let vec_j = &flat[j * dim..(j + 1) * dim];
                        let cos_sim = dot_product_fast(vec_i, vec_j).clamp(0.0, 1.0);
                        if cos_sim >= min_cos
                            && (skip_ssim
                                || verify_thumbnail_pair(
                                    &processed[idx_i],
                                    &processed[idx_j],
                                    min_ssim,
                                ))
                        {
                            pair_sims.insert(ordered_pair(idx_i, idx_j), cos_sim * 100.0);
                            uf.union(idx_i, idx_j);
                        }
                    }
                }
            }
        }
    }

    let mut components: HashMap<usize, Vec<usize>> = HashMap::new();
    for &idx in &hashable_indices {
        components.entry(uf.find(idx)).or_default().push(idx);
    }
    components.retain(|_, members| members.len() >= 2);

    let mut extent_cache: HashMap<PathBuf, ExtentSummary> = HashMap::new();
    let mut used_group_ids: HashSet<String> = HashSet::with_capacity(components.len());
    let mut groups: Vec<DuplicateGroup> = Vec::with_capacity(components.len());

    for (_, mut members) in components {
        members.sort_unstable();
        let mut group_edge_sims = Vec::new();
        for a_pos in 0..members.len() {
            for b_pos in (a_pos + 1)..members.len() {
                if let Some(&sim) = pair_sims.get(&ordered_pair(members[a_pos], members[b_pos])) {
                    group_edge_sims.push(sim);
                }
            }
        }
        let group_sim = if group_edge_sims.is_empty() {
            effective_sim
        } else {
            group_edge_sims.iter().sum::<f32>() / group_edge_sims.len() as f32
        };

        let items: Vec<DuplicateItem> = members
            .iter()
            .map(|&idx| {
                let p = &processed[idx];
                let allocated = inode_allocated
                    .get(&(p.file.lstat_dev, p.file.lstat_ino))
                    .copied()
                    .unwrap_or(p.file.allocated);
                let ext_summary = inspect_cached_extent(
                    platform,
                    &mut extent_cache,
                    &p.file.path,
                    p.file.scan_size,
                );
                DuplicateItem {
                    path: p.file.path.to_string_lossy().into_owned(),
                    name: p.file.name.clone(),
                    size: p.file.scan_size,
                    allocated,
                    mtime: p.file.scan_mtime_sec,
                    dev: p.file.lstat_dev,
                    ino: p.file.lstat_ino,
                    shared_extents: ext_summary.shared_bytes > 0,
                    in_recycle: p.file.in_recycle,
                    is_keeper: false,
                    locked_keeper: false,
                    similarity_pct: Some(group_sim),
                    width: p.width,
                    height: p.height,
                    codec: Some(p.codec.as_str().to_string()),
                    lossless: p.lossless,
                    exif_timestamp: p.exif_timestamp,
                    exif_fields: p.exif_fields,
                    corrupt: p.corrupt,
                    defect_reason: p.corrupt_reason.clone(),
                    physical_non_shared: Some(
                        ext_summary.physical_non_shared.min(p.file.scan_size),
                    ),
                    ..Default::default()
                }
            })
            .collect();

        let sig_hex = processed[members[0]]
            .signature
            .as_ref()
            .map(ParsedSignature::short_hex)
            .unwrap_or_else(|| "0000000000000000".to_string());

        let base_id = format!("image:{}:{}", params.hash_type.as_str(), sig_hex);
        let group_id = if used_group_ids.insert(base_id.clone()) {
            base_id
        } else {
            let mut suffix = 2usize;
            loop {
                let candidate = format!("{base_id}-{suffix}");
                if used_group_ids.insert(candidate.clone()) {
                    break candidate;
                }
                suffix += 1;
            }
        };

        groups.push(DuplicateGroup {
            id: group_id,
            kind: DedupeGroupKind::Image,
            hash: sig_hex,
            size: 0,
            reclaimable_bytes: 0,
            physical_reclaimable_bytes: 0,
            already_reflinked: false,
            items,
            mode: DedupeMode::Image,
            similarity_pct: Some(group_sim),
            clip_offset_secs: None,
        });
    }

    report.groups = groups;
    // Apply unified keeper priority (intact > resolution > lossless > EXIF > timestamp > path).
    apply_keep_policy(&mut report, &KeepPolicy::default());

    for group in &mut report.groups {
        let keeper_size = group.items.first().map(|i| i.size).unwrap_or(0);
        group.size = keeper_size;
        group.reclaimable_bytes = group.items.iter().skip(1).map(|i| i.size).sum();
        group.physical_reclaimable_bytes = group
            .items
            .iter()
            .skip(1)
            .map(|item| {
                let ext = inspect_cached_extent(
                    platform,
                    &mut extent_cache,
                    Path::new(&item.path),
                    item.size,
                );
                ext.physical_non_shared.min(item.size)
            })
            .sum();
        if let Some(keeper) = group.items.first_mut() {
            keeper.similarity_pct = Some(100.0);
        }
    }

    report.groups.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.hash.cmp(&b.hash))
    });

    report.groups_count = report.groups.len();
    report.file_groups_count = report.groups.len();
    report.duplicate_files_count = report
        .groups
        .iter()
        .map(|g| g.items.len().saturating_sub(1))
        .sum();
    report.reclaimable_bytes = report.groups.iter().map(|g| g.reclaimable_bytes).sum();
    report.physical_reclaimable_bytes = report
        .groups
        .iter()
        .map(|g| g.physical_reclaimable_bytes)
        .sum();
    report.files_hashed = files_hashed;
    report.duration_secs = started.elapsed().as_secs_f64();

    on_progress(DedupeProgress {
        stage: "complete".to_string(),
        files_done: files_hashed as u64,
        files_total: files_hashed as u64,
        bytes_hashed,
        pool_mode: last_pool_mode,
        active: false,
        error: String::new(),
    });

    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn read_and_fingerprint_image(
    item: &ScheduledFile,
    expected: &ExpectedFileMeta,
    file_entry: &FileEntry,
    codec: ImageCodecKind,
    hash_type: ImageHashType,
    hash_bits: u16,
    flag_corrupt_jpeg: bool,
    onnx_embedder: Option<&OnnxEmbedder>,
    cancel: &AtomicBool,
    buf: &mut [u8],
) -> Result<Option<ProcessedImage>, ReadFailure> {
    if cancel.load(Ordering::Acquire) {
        return Err(ReadFailure::Cancelled);
    }
    let mut f = File::open(&item.path).map_err(|_| ReadFailure::IoError)?;
    if !fstat_matches(&f, expected) {
        return Err(ReadFailure::Mutated);
    }

    let mut bytes = Vec::with_capacity((expected.size as usize).min(4 * 1024 * 1024));
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(ReadFailure::Cancelled);
        }
        let n = f.read(buf).map_err(|_| ReadFailure::IoError)?;
        if n == 0 {
            break;
        }
        if (bytes.len() as u64).saturating_add(n as u64) > expected.size {
            return Err(ReadFailure::Mutated);
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    if bytes.len() as u64 != expected.size || !fstat_matches(&f, expected) {
        return Err(ReadFailure::Mutated);
    }

    let exif_info = parse_exif_metadata(&bytes);
    let mut corrupt = false;
    let mut corrupt_reason: Option<String> = None;

    if flag_corrupt_jpeg
        && codec == ImageCodecKind::Jpeg
        && let Some(reason) = inspect_jpeg_header_and_eoi(&bytes)
    {
        corrupt = true;
        corrupt_reason = Some(reason);
    }

    let decoded = decode_image_with_fallback(&bytes, codec, corrupt_reason.as_deref());
    let img_opt = match decoded {
        Ok(img) => Some(img),
        Err(err_reason) => {
            if codec == ImageCodecKind::Jpeg && flag_corrupt_jpeg {
                corrupt = true;
                if corrupt_reason.is_none() {
                    corrupt_reason = Some(err_reason);
                }
            }
            None
        }
    };

    let Some(mut img) = img_opt else {
        return Ok(Some(ProcessedImage {
            file: file_entry.clone(),
            codec,
            width: None,
            height: None,
            lossless: codec.is_lossless_by_format(Some(&bytes)),
            exif_fields: exif_info.fields_count,
            exif_timestamp: exif_info.timestamp,
            corrupt,
            corrupt_reason,
            signature: None,
            thumb: None,
        }));
    };

    // Inspect 8x8 JPEG MCU boundaries BEFORE applying EXIF orientation so non-mod-8
    // rotations/flips cannot shift the native JPEG block grid off `x % 8 == 0`.
    if flag_corrupt_jpeg
        && codec == ImageCodecKind::Jpeg
        && !corrupt
        && has_extreme_jpeg_blockiness(&img)
    {
        corrupt = true;
        corrupt_reason = Some("extreme JPEG blockiness".to_string());
    }

    if exif_info.orientation > 1 {
        img = apply_exif_orientation(img, exif_info.orientation);
    }

    let width = img.width();
    let height = img.height();

    let thumb_img = img
        .resize_exact(THUMB_SIZE as u32, THUMB_SIZE as u32, FilterType::Lanczos3)
        .to_luma8();
    let mut thumb = [0u8; THUMB_BYTES];
    thumb.copy_from_slice(thumb_img.as_raw());

    let signature = compute_image_signature(&img, &thumb, hash_type, hash_bits, onnx_embedder);
    let lossless = codec.is_lossless_by_format(Some(&bytes));

    Ok(Some(ProcessedImage {
        file: file_entry.clone(),
        codec,
        width: Some(width),
        height: Some(height),
        lossless,
        exif_fields: exif_info.fields_count,
        exif_timestamp: exif_info.timestamp,
        corrupt,
        corrupt_reason,
        signature,
        thumb: Some(thumb),
    }))
}

fn inspect_jpeg_header_and_eoi(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Some("invalid JPEG header".to_string());
    }
    let last_nonzero = bytes.iter().rposition(|&b| b != 0)?;
    let trimmed = &bytes[..=last_nonzero];
    let tail_window = &trimmed[trimmed.len().saturating_sub(16)..];
    if !tail_window.windows(2).any(|w| w == [0xFF, 0xD9]) {
        return Some("truncated JPEG (missing EOI)".to_string());
    }
    None
}

fn decode_bytes_with_limits(
    bytes: &[u8],
    format: Option<image::ImageFormat>,
) -> Result<DynamicImage, image::ImageError> {
    const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    let mut reader = match format {
        Some(fmt) => {
            let mut r = image::ImageReader::new(Cursor::new(bytes));
            r.set_format(fmt);
            r
        }
        None => image::ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(image::ImageError::IoError)?,
    };
    reader.limits(limits);
    reader.decode()
}

fn decode_image_with_fallback(
    bytes: &[u8],
    codec: ImageCodecKind,
    defect_hint: Option<&str>,
) -> Result<DynamicImage, String> {
    let format = match codec {
        ImageCodecKind::Jpeg => image::ImageFormat::Jpeg,
        ImageCodecKind::Png => image::ImageFormat::Png,
        ImageCodecKind::Webp => image::ImageFormat::WebP,
        ImageCodecKind::Gif => image::ImageFormat::Gif,
        ImageCodecKind::Bmp => image::ImageFormat::Bmp,
        ImageCodecKind::Tiff => image::ImageFormat::Tiff,
        ImageCodecKind::Ico => image::ImageFormat::Ico,
    };
    if let Ok(img) = decode_bytes_with_limits(bytes, Some(format)) {
        return Ok(img);
    }
    // For truncated JPEGs missing EOI, append EOI to a temporary buffer so perceptual
    // matching can still pair the partial image against an intact duplicate.
    if codec == ImageCodecKind::Jpeg
        && defect_hint.is_some_and(|r| r.contains("missing EOI"))
        && bytes.len() >= 2
        && bytes[0] == 0xFF
        && bytes[1] == 0xD8
    {
        let mut patched = Vec::with_capacity(bytes.len() + 2);
        patched.extend_from_slice(bytes);
        patched.extend_from_slice(&[0xFF, 0xD9]);
        if let Ok(img) = decode_bytes_with_limits(&patched, Some(format)) {
            return Ok(img);
        }
    }
    decode_bytes_with_limits(bytes, None).map_err(|_| "decode error".to_string())
}

fn has_extreme_jpeg_blockiness(img: &DynamicImage) -> bool {
    let full_w = img.width() as usize;
    let full_h = img.height() as usize;
    if full_w < 32 || full_h < 32 {
        return false;
    }

    // Sample up to an 8-aligned 1024x1024 centered window directly from the decoded pixel
    // buffer with zero heap allocation (avoids 48 MB `to_luma8()` clones on 48 MP photos).
    const MAX_WINDOW: usize = 1024;
    let x0 = ((full_w.saturating_sub(MAX_WINDOW)) / 2) & !7;
    let y0 = ((full_h.saturating_sub(MAX_WINDOW)) / 2) & !7;
    let x1 = (x0 + MAX_WINDOW).min(full_w);
    let y1 = (y0 + MAX_WINDOW).min(full_h);

    let mut boundary_sum = 0u64;
    let mut boundary_cnt = 0u64;
    let mut interior_sum = 0u64;
    let mut interior_cnt = 0u64;

    match img {
        DynamicImage::ImageRgb8(rgb) => {
            let raw = rgb.as_raw();
            for y in y0..y1 {
                let row = &raw[(y * full_w) * 3..((y + 1) * full_w) * 3];
                let p0 = x0 * 3;
                let mut prev = (77 * i32::from(row[p0])
                    + 150 * i32::from(row[p0 + 1])
                    + 29 * i32::from(row[p0 + 2]))
                    >> 8;
                for x in (x0 + 1)..x1 {
                    let p = x * 3;
                    let cur = (77 * i32::from(row[p])
                        + 150 * i32::from(row[p + 1])
                        + 29 * i32::from(row[p + 2]))
                        >> 8;
                    let diff = (cur - prev).unsigned_abs() as u64;
                    prev = cur;
                    if x.is_multiple_of(8) {
                        boundary_sum += diff;
                        boundary_cnt += 1;
                    } else {
                        interior_sum += diff;
                        interior_cnt += 1;
                    }
                }
            }
        }
        DynamicImage::ImageLuma8(gray) => {
            let raw = gray.as_raw();
            for y in y0..y1 {
                let row = &raw[y * full_w..(y + 1) * full_w];
                let mut prev = i32::from(row[x0]);
                for (x, &px) in row.iter().enumerate().take(x1).skip(x0 + 1) {
                    let cur = i32::from(px);
                    let diff = (cur - prev).unsigned_abs() as u64;
                    prev = cur;
                    if x.is_multiple_of(8) {
                        boundary_sum += diff;
                        boundary_cnt += 1;
                    } else {
                        interior_sum += diff;
                        interior_cnt += 1;
                    }
                }
            }
        }
        DynamicImage::ImageRgba8(rgba) => {
            let raw = rgba.as_raw();
            for y in y0..y1 {
                let row = &raw[(y * full_w) * 4..((y + 1) * full_w) * 4];
                let p0 = x0 * 4;
                let mut prev = (77 * i32::from(row[p0])
                    + 150 * i32::from(row[p0 + 1])
                    + 29 * i32::from(row[p0 + 2]))
                    >> 8;
                for x in (x0 + 1)..x1 {
                    let p = x * 4;
                    let cur = (77 * i32::from(row[p])
                        + 150 * i32::from(row[p + 1])
                        + 29 * i32::from(row[p + 2]))
                        >> 8;
                    let diff = (cur - prev).unsigned_abs() as u64;
                    prev = cur;
                    if x.is_multiple_of(8) {
                        boundary_sum += diff;
                        boundary_cnt += 1;
                    } else {
                        interior_sum += diff;
                        interior_cnt += 1;
                    }
                }
            }
        }
        _ => {
            let cropped = img
                .crop_imm(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32)
                .to_luma8();
            let cw = cropped.width() as usize;
            let ch = cropped.height() as usize;
            let raw = cropped.as_raw();
            for y in 0..ch {
                let row = &raw[y * cw..(y + 1) * cw];
                let mut prev = i32::from(row[0]);
                for (x, &px) in row.iter().enumerate().take(cw).skip(1) {
                    let cur = i32::from(px);
                    let diff = (cur - prev).unsigned_abs() as u64;
                    prev = cur;
                    if (x0 + x).is_multiple_of(8) {
                        boundary_sum += diff;
                        boundary_cnt += 1;
                    } else {
                        interior_sum += diff;
                        interior_cnt += 1;
                    }
                }
            }
        }
    }
    if boundary_cnt == 0 || interior_cnt == 0 {
        return false;
    }
    let boundary_avg = boundary_sum as f64 / boundary_cnt as f64;
    let interior_avg = interior_sum as f64 / interior_cnt as f64;
    interior_avg >= 1.0 && boundary_avg >= 30.0 && boundary_avg > interior_avg * 5.0
}

fn parse_exif_metadata(bytes: &[u8]) -> ExifInfo {
    let Ok(exif) = exif::Reader::new().read_from_container(&mut Cursor::new(bytes)) else {
        return ExifInfo::default();
    };
    let fields_count = exif.fields().count().min(u16::MAX as usize) as u16;
    let orientation = exif
        .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .map(|v| v.min(u32::from(u16::MAX)) as u16)
        .unwrap_or(1);

    let mut dt_original: Option<i64> = None;
    let mut dt_digitized: Option<i64> = None;
    let mut dt_primary: Option<i64> = None;
    for field in exif.fields() {
        let parsed = match &field.value {
            exif::Value::Ascii(vecs) => vecs
                .first()
                .and_then(|raw| std::str::from_utf8(raw).ok())
                .and_then(parse_exif_datetime),
            _ => None,
        };
        let Some(ts) = parsed else {
            continue;
        };
        match field.tag {
            exif::Tag::DateTimeOriginal => dt_original.get_or_insert(ts),
            exif::Tag::DateTimeDigitized => dt_digitized.get_or_insert(ts),
            exif::Tag::DateTime => dt_primary.get_or_insert(ts),
            _ => continue,
        };
    }
    let timestamp = dt_original.or(dt_digitized).or(dt_primary);

    ExifInfo {
        orientation,
        fields_count,
        timestamp,
    }
}

fn parse_exif_datetime(raw: &str) -> Option<i64> {
    let trimmed = raw.trim().trim_end_matches('\0');
    let (date_part, time_part) = trimmed.split_once(' ')?;
    let mut d_it = date_part.split(':');
    let year: i64 = d_it.next()?.parse().ok()?;
    let month: i64 = d_it.next()?.parse().ok()?;
    let day: i64 = d_it.next()?.parse().ok()?;
    let mut t_it = time_part.split(':');
    let hour: i64 = t_it.next()?.parse().ok()?;
    let minute: i64 = t_it.next()?.parse().ok()?;
    let second: i64 = t_it.next()?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    // Howard Hinnant's days_from_civil algorithm.
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

fn apply_exif_orientation(img: DynamicImage, orientation: u16) -> DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

/// Decodes `bytes` according to `path`'s extension (applying EXIF orientation),
/// resizes down to fit within `max_dim` (clamped `64..=2048`), and encodes a
/// JPEG (for JPEG inputs) or PNG preview with its matching MIME type.
pub fn render_oriented_image_preview(
    bytes: &[u8],
    path: &Path,
    max_dim: u32,
) -> Result<(Vec<u8>, &'static str), String> {
    let codec =
        ImageCodecKind::from_path(path).ok_or_else(|| "unsupported image extension".to_string())?;
    let exif_info = parse_exif_metadata(bytes);
    let defect_hint = if codec == ImageCodecKind::Jpeg {
        inspect_jpeg_header_and_eoi(bytes)
    } else {
        None
    };
    let mut img = decode_image_with_fallback(bytes, codec, defect_hint.as_deref())?;
    if exif_info.orientation > 1 {
        img = apply_exif_orientation(img, exif_info.orientation);
    }
    let clamped_dim = max_dim.clamp(64, 2048);
    if img.width() > clamped_dim || img.height() > clamped_dim {
        img = img.resize(clamped_dim, clamped_dim, FilterType::Triangle);
    }

    let mut out = Vec::new();
    if codec == ImageCodecKind::Jpeg {
        let rgb = img.to_rgb8();
        let mut cursor = Cursor::new(&mut out);
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, 85);
        rgb.write_with_encoder(enc)
            .map_err(|e| format!("jpeg encode failed: {e}"))?;
        Ok((out, "image/jpeg"))
    } else {
        let mut cursor = Cursor::new(&mut out);
        if img.write_to(&mut cursor, image::ImageFormat::Png).is_err() {
            out.clear();
            let rgba = DynamicImage::ImageRgba8(img.to_rgba8());
            rgba.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
                .map_err(|e| format!("png encode failed: {e}"))?;
        }
        Ok((out, "image/png"))
    }
}

fn compute_image_signature(
    img: &DynamicImage,
    thumb_luma32: &[u8; THUMB_BYTES],
    hash_type: ImageHashType,
    hash_bits: u16,
    onnx_embedder: Option<&OnnxEmbedder>,
) -> Option<ParsedSignature> {
    match hash_type {
        ImageHashType::PHash => Some(ParsedSignature::Bit(compute_phash(thumb_luma32, hash_bits))),
        ImageHashType::DHash => Some(ParsedSignature::Bit(compute_dhash(img, hash_bits))),
        ImageHashType::WHash => Some(ParsedSignature::Bit(compute_whash(img, hash_bits))),
        ImageHashType::Haar => Some(ParsedSignature::Haar(Box::new(compute_haar_signature(img)))),
        ImageHashType::Cnn => {
            if let Some(embedder) = onnx_embedder {
                // Never poison the "cnn_onnx" (1024-D) namespace with 128-D fallback vectors.
                embedder.embed(img).map(ParsedSignature::Cnn)
            } else {
                Some(ParsedSignature::Cnn(compute_cnn_embedding(img)))
            }
        }
    }
}

fn dct32_lut() -> &'static [[f64; 32]; 16] {
    static LUT: OnceLock<[[f64; 32]; 16]> = OnceLock::new();
    LUT.get_or_init(|| {
        const N: usize = 32;
        let mut table = [[0.0f64; N]; 16];
        for (u, row) in table.iter_mut().enumerate() {
            let alpha = if u == 0 {
                (1.0 / N as f64).sqrt()
            } else {
                (2.0 / N as f64).sqrt()
            };
            for (x, slot) in row.iter_mut().enumerate() {
                let angle =
                    std::f64::consts::PI * (u as f64) * (2.0 * (x as f64) + 1.0) / (2.0 * N as f64);
                *slot = alpha * angle.cos();
            }
        }
        table
    })
}

fn compute_phash(thumb_luma32: &[u8; THUMB_BYTES], bits: u16) -> BitHash {
    const N: usize = 32;
    let side = if bits <= 64 { 8 } else { 16 };
    let lut = dct32_lut();

    // Separable 2D Type-II DCT restricted strictly to the low-frequency `side x side` block
    // using the precomputed static cosine+alpha LUT (0 trig calls per image).
    let mut row_dct = [[0.0f64; 16]; N];
    for (y, dst_row) in row_dct.iter_mut().enumerate() {
        let px_row = &thumb_luma32[y * N..(y + 1) * N];
        for (u, dst_slot) in dst_row.iter_mut().enumerate().take(side) {
            let basis = &lut[u];
            let mut sum = 0.0f64;
            for x in 0..N {
                sum += f64::from(px_row[x]) * basis[x];
            }
            *dst_slot = sum;
        }
    }

    let mut dct = [0.0f64; 256];
    let dct_len = side * side;
    for v in 0..side {
        let basis_v = &lut[v];
        for u in 0..side {
            let mut sum = 0.0f64;
            for y in 0..N {
                sum += row_dct[y][u] * basis_v[y];
            }
            dct[v * side + u] = sum;
        }
    }

    // Exclude DC component (0, 0) from median so brightness shifts do not skew the hash.
    let mut ac_values: Vec<f64> = dct[1..dct_len].to_vec();
    let med = median_f64(&mut ac_values);
    let mut hash = BitHash::new(bits);
    for (idx, &val) in dct[..dct_len].iter().enumerate().skip(1) {
        if val > med {
            hash.set_bit(idx);
        }
    }
    hash
}

fn compute_dhash(img: &DynamicImage, bits: u16) -> BitHash {
    let mut hash = BitHash::new(bits);
    if bits <= 64 {
        let gray = img.resize_exact(9, 8, FilterType::Lanczos3).to_luma8();
        let mut bit_idx = 0usize;
        for y in 0..8 {
            for x in 0..8 {
                let left = gray.get_pixel(x, y).0[0];
                let right = gray.get_pixel(x + 1, y).0[0];
                if left > right {
                    hash.set_bit(bit_idx);
                }
                bit_idx += 1;
            }
        }
    } else {
        // 128 horizontal gradient bits + 128 vertical gradient bits = 256 bits.
        let horiz = img.resize_exact(17, 8, FilterType::Lanczos3).to_luma8();
        let mut bit_idx = 0usize;
        for y in 0..8 {
            for x in 0..16 {
                if horiz.get_pixel(x, y).0[0] > horiz.get_pixel(x + 1, y).0[0] {
                    hash.set_bit(bit_idx);
                }
                bit_idx += 1;
            }
        }
        let vert = img.resize_exact(16, 9, FilterType::Lanczos3).to_luma8();
        for y in 0..8 {
            for x in 0..16 {
                if vert.get_pixel(x, y).0[0] > vert.get_pixel(x, y + 1).0[0] {
                    hash.set_bit(bit_idx);
                }
                bit_idx += 1;
            }
        }
    }
    hash
}

fn compute_whash(img: &DynamicImage, bits: u16) -> BitHash {
    const N: usize = 64;
    let gray = img
        .resize_exact(N as u32, N as u32, FilterType::Lanczos3)
        .to_luma8();
    let mut buf = vec![0.0f64; N * N];
    for y in 0..N {
        for x in 0..N {
            buf[y * N + x] = f64::from(gray.get_pixel(x as u32, y as u32).0[0]);
        }
    }

    let target_side = if bits <= 64 { 8 } else { 16 };
    let levels = if bits <= 64 { 3 } else { 2 };
    haar_2d_levels(&mut buf, N, levels);

    let mut ll = Vec::with_capacity(target_side * target_side);
    for y in 0..target_side {
        for x in 0..target_side {
            ll.push(buf[y * N + x]);
        }
    }
    let mut sorted = ll.clone();
    let med = median_f64(&mut sorted);
    let mut hash = BitHash::new(bits);
    for (i, val) in ll.into_iter().enumerate() {
        if val > med {
            hash.set_bit(i);
        }
    }
    hash
}

fn haar_2d_levels(buf: &mut [f64], stride: usize, levels: usize) {
    let mut size = stride;
    let inv_sqrt2 = std::f64::consts::FRAC_1_SQRT_2;
    let mut temp = vec![0.0f64; stride];
    for _ in 0..levels {
        if size < 2 {
            break;
        }
        let half = size / 2;
        for y in 0..size {
            let row = y * stride;
            for x in 0..half {
                let a = buf[row + 2 * x];
                let b = buf[row + 2 * x + 1];
                temp[x] = (a + b) * inv_sqrt2;
                temp[half + x] = (a - b) * inv_sqrt2;
            }
            buf[row..row + size].copy_from_slice(&temp[..size]);
        }
        for x in 0..size {
            for y in 0..half {
                let a = buf[(2 * y) * stride + x];
                let b = buf[(2 * y + 1) * stride + x];
                temp[y] = (a + b) * inv_sqrt2;
                temp[half + y] = (a - b) * inv_sqrt2;
            }
            for y in 0..size {
                buf[y * stride + x] = temp[y];
            }
        }
        size = half;
    }
}

fn compute_haar_signature(img: &DynamicImage) -> HaarSignature {
    const N: usize = 128;
    let rgb: RgbImage = img
        .resize_exact(N as u32, N as u32, FilterType::Lanczos3)
        .to_rgb8();

    let mut y_plane = vec![0.0f64; N * N];
    let mut i_plane = vec![0.0f64; N * N];
    let mut q_plane = vec![0.0f64; N * N];
    for y in 0..N {
        for x in 0..N {
            let p = rgb.get_pixel(x as u32, y as u32).0;
            let r = f64::from(p[0]);
            let g = f64::from(p[1]);
            let b = f64::from(p[2]);
            let idx = y * N + x;
            y_plane[idx] = 0.299 * r + 0.587 * g + 0.114 * b;
            i_plane[idx] = 0.596 * r - 0.274 * g - 0.322 * b;
            q_plane[idx] = 0.211 * r - 0.523 * g + 0.312 * b;
        }
    }

    let mut dc = [0.0f32; 3];
    let mut coeffs = [[(0u16, 0i8); HAAR_TOP_COEFFS]; 3];

    for (ch_idx, plane) in [&mut y_plane, &mut i_plane, &mut q_plane]
        .into_iter()
        .enumerate()
    {
        haar_2d_levels(plane, N, 7);
        // Normalize DC back to [0..255] scale (each of 7 levels multiplies by sqrt(2)^2 / 2?
        // With 1/sqrt(2) orthonormal 2D Haar over 7 levels, DC is scaled by 2^7 = 128).
        dc[ch_idx] = (plane[0] / (N as f64)) as f32;

        let mut ranked: Vec<(u16, i8, f64)> = plane
            .iter()
            .enumerate()
            .skip(1)
            .map(|(idx, &val)| {
                let sign = if val >= 0.0 { 1i8 } else { -1i8 };
                (idx as u16, sign, val.abs())
            })
            .collect();
        ranked.select_nth_unstable_by(HAAR_TOP_COEFFS - 1, |a, b| b.2.total_cmp(&a.2));
        let mut top: Vec<(u16, i8)> = ranked[..HAAR_TOP_COEFFS]
            .iter()
            .map(|&(idx, sign, _)| (idx, sign))
            .collect();
        top.sort_unstable_by_key(|&(idx, _)| idx);
        for (slot, pair) in coeffs[ch_idx].iter_mut().zip(top) {
            *slot = pair;
        }
    }

    HaarSignature { dc, coeffs }
}

/// Pure-Rust 128-dim L2-normalized multi-scale spatial color + HOG perceptual descriptor.
fn compute_cnn_embedding(img: &DynamicImage) -> Vec<f32> {
    const N: usize = 64;
    let rgb = img
        .resize_exact(N as u32, N as u32, FilterType::Lanczos3)
        .to_rgb8();

    let mut l_plane = vec![0.0f32; N * N];
    let mut rg_plane = vec![0.0f32; N * N];
    let mut yb_plane = vec![0.0f32; N * N];

    for y in 0..N {
        for x in 0..N {
            let p = rgb.get_pixel(x as u32, y as u32).0;
            let r = f32::from(p[0]) / 255.0;
            let g = f32::from(p[1]) / 255.0;
            let b = f32::from(p[2]) / 255.0;
            let idx = y * N + x;
            l_plane[idx] = 0.299 * r + 0.587 * g + 0.114 * b;
            rg_plane[idx] = (r - g + 1.0) * 0.5;
            yb_plane[idx] = ((r + g) * 0.5 - b + 1.0) * 0.5;
        }
    }

    let mut feat = Vec::with_capacity(CNN_DIM);

    // 1. 2x2 grid color mean + std (4 * 6 = 24 dims).
    for gy in 0..2 {
        for gx in 0..2 {
            for plane in [&l_plane, &rg_plane, &yb_plane] {
                let (mean, std) = region_mean_std(plane, N, gx * 32, gy * 32, 32, 32);
                feat.push(mean);
                feat.push(std);
            }
        }
    }

    // 2. 4x4 grid color means (16 * 3 = 48 dims).
    for gy in 0..4 {
        for gx in 0..4 {
            for plane in [&l_plane, &rg_plane, &yb_plane] {
                let (mean, _) = region_mean_std(plane, N, gx * 16, gy * 16, 16, 16);
                feat.push(mean);
            }
        }
    }

    // 3. 2x2 grid 8-bin HOG (4 * 8 = 32 dims) + global 8-bin HOG (8 dims).
    let mut global_hog = [0.0f32; 8];
    for gy in 0..2 {
        for gx in 0..2 {
            let hog = region_hog8(&l_plane, N, gx * 32, gy * 32, 32, 32);
            for (b_idx, &val) in hog.iter().enumerate() {
                feat.push(val);
                global_hog[b_idx] += val * 0.25;
            }
        }
    }
    feat.extend_from_slice(&global_hog);

    // 4. Global 16-bin luminance histogram (16 dims). Total = 24 + 48 + 32 + 8 + 16 = 128 dims.
    let mut l_hist = [0.0f32; 16];
    let total_px = (N * N) as f32;
    for &l in &l_plane {
        let bin = ((l * 15.999) as usize).min(15);
        l_hist[bin] += 1.0 / total_px;
    }
    feat.extend_from_slice(&l_hist);

    // L2-normalize.
    let norm = feat.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 1e-12 {
        for v in &mut feat {
            *v /= norm;
        }
    }
    feat
}

fn region_mean_std(
    plane: &[f32],
    stride: usize,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> (f32, f32) {
    let n = (w * h) as f32;
    let mut sum = 0.0f32;
    let mut sum_sq = 0.0f32;
    for y in y0..y0 + h {
        let row = &plane[y * stride..y * stride + stride];
        for &v in &row[x0..x0 + w] {
            sum += v;
            sum_sq += v * v;
        }
    }
    let mean = sum / n;
    let var = (sum_sq / n - mean * mean).max(0.0);
    (mean, var.sqrt())
}

fn region_hog8(
    l_plane: &[f32],
    stride: usize,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> [f32; 8] {
    let mut bins = [0.0f32; 8];
    let y_start = (y0 + 1).max(1);
    let y_end = (y0 + h).min(stride - 1);
    let x_start = (x0 + 1).max(1);
    let x_end = (x0 + w).min(stride - 1);

    for y in y_start..y_end {
        for x in x_start..x_end {
            let gx = l_plane[y * stride + (x + 1)] - l_plane[y * stride + (x - 1)];
            let gy = l_plane[(y + 1) * stride + x] - l_plane[(y - 1) * stride + x];
            let mag = (gx * gx + gy * gy).sqrt();
            if mag > 1e-6 {
                let mut angle = gy.atan2(gx);
                if angle < 0.0 {
                    angle += std::f32::consts::PI;
                }
                let bin = ((angle / std::f32::consts::PI) * 8.0) as usize % 8;
                bins[bin] += mag;
            }
        }
    }
    let norm = bins.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 1e-12 {
        for b in &mut bins {
            *b /= norm;
        }
    }
    bins
}

#[cfg(test)]
#[allow(clippy::ptr_arg)]
fn l2_distance(a: &Vec<f32>, b: &Vec<f32>) -> f32 {
    if a.len() != b.len() {
        return f32::INFINITY;
    }
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| {
            let d = x - y;
            d * d
        })
        .sum::<f32>()
        .sqrt()
}

fn compute_4block_norms(v: &[f32]) -> [f32; 4] {
    let len = v.len();
    let q1 = len / 4;
    let q2 = len / 2;
    let q3 = (3 * len) / 4;
    let s0: f32 = v[..q1].iter().map(|&x| x * x).sum();
    let s1: f32 = v[q1..q2].iter().map(|&x| x * x).sum();
    let s2: f32 = v[q2..q3].iter().map(|&x| x * x).sum();
    let s3: f32 = v[q3..].iter().map(|&x| x * x).sum();
    [s0.sqrt(), s1.sqrt(), s2.sqrt(), s3.sqrt()]
}

#[inline]
fn dot_product_fast(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0f32; 8];
    let (a_chunks, a_rem) = a.as_chunks::<8>();
    let (b_chunks, b_rem) = b.as_chunks::<8>();
    for (ac, bc) in a_chunks.iter().zip(b_chunks.iter()) {
        for k in 0..8 {
            acc[k] += ac[k] * bc[k];
        }
    }
    let mut sum = (acc[0] + acc[1]) + (acc[2] + acc[3]) + (acc[4] + acc[5]) + (acc[6] + acc[7]);
    for (&x, &y) in a_rem.iter().zip(b_rem.iter()) {
        sum += x * y;
    }
    sum
}

fn min_ssim_for_threshold(sim_pct: f32) -> f32 {
    ((sim_pct / 100.0) - 0.30).clamp(0.45, 0.72)
}

fn verify_thumbnail_pair(a: &ProcessedImage, b: &ProcessedImage, min_ssim: f32) -> bool {
    let (Some(ta), Some(tb)) = (&a.thumb, &b.thumb) else {
        return false;
    };
    windowed_ssim_32x32(ta, tb) >= min_ssim
}

/// Computes mean `8x8` windowed SSIM (stride 4) over `32x32` grayscale thumbnails.
fn windowed_ssim_32x32(a: &[u8; THUMB_BYTES], b: &[u8; THUMB_BYTES]) -> f32 {
    const C1: f64 = 6.5025; // (0.01 * 255)^2
    const C2: f64 = 58.5225; // (0.03 * 255)^2
    const WIN: usize = 8;
    const STRIDE: usize = 4;

    let mut total_ssim = 0.0f64;
    let mut windows = 0usize;

    let mut wy = 0usize;
    while wy + WIN <= THUMB_SIZE {
        let mut wx = 0usize;
        while wx + WIN <= THUMB_SIZE {
            let mut sum_a = 0.0f64;
            let mut sum_b = 0.0f64;
            let mut sum_a2 = 0.0f64;
            let mut sum_b2 = 0.0f64;
            let mut sum_ab = 0.0f64;

            for dy in 0..WIN {
                let row = (wy + dy) * THUMB_SIZE + wx;
                for dx in 0..WIN {
                    let va = f64::from(a[row + dx]);
                    let vb = f64::from(b[row + dx]);
                    sum_a += va;
                    sum_b += vb;
                    sum_a2 += va * va;
                    sum_b2 += vb * vb;
                    sum_ab += va * vb;
                }
            }

            let n = (WIN * WIN) as f64;
            let mu_a = sum_a / n;
            let mu_b = sum_b / n;
            let var_a = (sum_a2 / n - mu_a * mu_a).max(0.0);
            let var_b = (sum_b2 / n - mu_b * mu_b).max(0.0);
            let cov = sum_ab / n - mu_a * mu_b;

            let num = (2.0 * mu_a * mu_b + C1) * (2.0 * cov + C2);
            let den = (mu_a * mu_a + mu_b * mu_b + C1) * (var_a + var_b + C2);
            total_ssim += num / den;
            windows += 1;
            wx += STRIDE;
        }
        wy += STRIDE;
    }

    if windows == 0 {
        0.0
    } else {
        (total_ssim / windows as f64) as f32
    }
}

fn median_f64(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mid = values.len() / 2;
    values.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        let lower = values[..mid]
            .iter()
            .copied()
            .max_by(|a, b| a.total_cmp(b))
            .unwrap_or(values[mid]);
        (lower + values[mid]) * 0.5
    }
}

fn ordered_pair(a: usize, b: usize) -> (usize, usize) {
    if a <= b { (a, b) } else { (b, a) }
}

fn combine_mtime_ns(sec: i64, nsec: u32) -> i64 {
    sec.saturating_mul(1_000_000_000)
        .saturating_add(i64::from(nsec))
}

fn path_has_syno_resource(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(n) => n.to_string_lossy() == "@SynoResource",
        _ => false,
    })
}

fn check_cancelled(
    cancel: &AtomicBool,
    stage: &str,
    files_done: u64,
    files_total: u64,
    bytes_hashed: u64,
    pool_mode: &str,
    on_progress: &impl Fn(DedupeProgress),
) -> bool {
    if cancel.load(Ordering::Acquire) {
        emit_cancelled(
            stage,
            files_done,
            files_total,
            bytes_hashed,
            pool_mode,
            on_progress,
        );
        return true;
    }
    false
}

fn emit_cancelled(
    stage: &str,
    files_done: u64,
    files_total: u64,
    bytes_hashed: u64,
    pool_mode: &str,
    on_progress: &impl Fn(DedupeProgress),
) {
    on_progress(DedupeProgress {
        stage: stage.to_string(),
        files_done,
        files_total,
        bytes_hashed,
        pool_mode: pool_mode.to_string(),
        active: false,
        error: "cancelled".to_string(),
    });
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::{Arc, Mutex};

    use image::{ImageBuffer, Rgb};
    use tempfile::TempDir;

    use super::*;
    use crate::models::ScanOptions;
    use crate::platform::MockPlatform;
    use crate::scanner::Scanner;

    static ONNX_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(feature = "onnx")]
    struct OnnxEnvGuard(Option<std::ffi::OsString>);

    #[cfg(feature = "onnx")]
    impl OnnxEnvGuard {
        fn set(path: &Path) -> Self {
            let prev = std::env::var_os("SYNDIRSTAT_ONNX_MODEL");
            // SAFETY: callers hold `ONNX_ENV_LOCK`, serializing all `SYNDIRSTAT_ONNX_MODEL` reads/writes in tests.
            unsafe {
                std::env::set_var("SYNDIRSTAT_ONNX_MODEL", path);
            }
            Self(prev)
        }
    }

    #[cfg(feature = "onnx")]
    impl Drop for OnnxEnvGuard {
        fn drop(&mut self) {
            // SAFETY: callers hold `ONNX_ENV_LOCK`, serializing all `SYNDIRSTAT_ONNX_MODEL` reads/writes in tests.
            unsafe {
                if let Some(val) = self.0.take() {
                    std::env::set_var("SYNDIRSTAT_ONNX_MODEL", val);
                } else {
                    std::env::remove_var("SYNDIRSTAT_ONNX_MODEL");
                }
            }
        }
    }

    fn generate_landscape_photo(w: u32, h: u32) -> DynamicImage {
        let img = ImageBuffer::from_fn(w, h, |x, y| {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            if fy < 0.45 {
                // Sky gradient with sun disc.
                let dx = fx - 0.72;
                let dy = fy - 0.20;
                if dx * dx + dy * dy < 0.008 {
                    Rgb([255, 242, 160])
                } else {
                    let r = (70.0 + 70.0 * fx) as u8;
                    let g = (130.0 + 60.0 * (1.0 - fy)) as u8;
                    let b = (210.0 + 35.0 * (1.0 - fy)) as u8;
                    Rgb([r, g, b])
                }
            } else if fy < 0.65 {
                // Mountain ridge silhouette.
                let ridge = 0.45 + 0.14 * ((fx * 9.0).sin() * 0.5 + 0.5);
                if fy < ridge {
                    Rgb([115, 160, 215])
                } else {
                    Rgb([62, 74, 88])
                }
            } else {
                // Foreground meadow + dark house box on left.
                if (0.18..0.38).contains(&fx) && (0.68..0.88).contains(&fy) {
                    Rgb([145, 55, 45])
                } else {
                    let r = (45.0 + 35.0 * fx) as u8;
                    let g = (115.0 + 55.0 * fy) as u8;
                    let b = (40.0 + 25.0 * (1.0 - fx)) as u8;
                    Rgb([r, g, b])
                }
            }
        });
        DynamicImage::ImageRgb8(img)
    }

    fn generate_unrelated_checker_photo(w: u32, h: u32) -> DynamicImage {
        let img = ImageBuffer::from_fn(w, h, |x, y| {
            let cx = (x / 16) % 2;
            let cy = (y / 16) % 2;
            if (cx ^ cy) == 0 {
                Rgb([235, 30, 190])
            } else {
                Rgb([15, 220, 40])
            }
        });
        DynamicImage::ImageRgb8(img)
    }

    /// Wraps a JPEG byte stream with a minimal TIFF/EXIF APP1 segment containing Orientation + DateTimeOriginal.
    fn inject_minimal_exif_jpeg(jpeg_bytes: &[u8], orientation: u16, datetime: &str) -> Vec<u8> {
        assert_eq!(&jpeg_bytes[0..2], &[0xFF, 0xD8]);
        let mut dt_bytes = datetime.as_bytes().to_vec();
        dt_bytes.push(0); // NUL terminator (20 bytes for "YYYY:MM:DD HH:MM:SS\0")
        assert_eq!(dt_bytes.len(), 20);

        // Little-endian TIFF header + 1 IFD with 2 entries (Orientation 0x0112, DateTimeOriginal 0x9003).
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset

        // IFD0: 2 entries -> 2 + 2*12 + 4 = 30 bytes, data starts at offset 8 + 30 = 38.
        tiff.extend_from_slice(&2u16.to_le_bytes());
        // Entry 1: Orientation (0x0112), SHORT (3), count 1, inline value.
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        // Entry 2: DateTime (0x0132 in IFD0), ASCII (2), count 20, offset 38.
        tiff.extend_from_slice(&0x0132u16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&(dt_bytes.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&38u32.to_le_bytes());
        // Next IFD offset = 0
        tiff.extend_from_slice(&0u32.to_le_bytes());
        // Offset 38: DateTimeOriginal string
        tiff.extend_from_slice(&dt_bytes);

        let app1_payload_len = 6 + tiff.len() + 2; // "Exif\0\0" + tiff + length field
        let mut out = Vec::with_capacity(jpeg_bytes.len() + app1_payload_len + 2);
        out.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        out.extend_from_slice(&(app1_payload_len as u16).to_be_bytes());
        out.extend_from_slice(b"Exif\0\0");
        out.extend_from_slice(&tiff);
        out.extend_from_slice(&jpeg_bytes[2..]);
        out
    }

    fn scan_temp_root(root: &Path) -> ScanSnapshot {
        let scanner = Scanner::new(Arc::new(MockPlatform::default()));
        scanner.scan_path(root, ScanOptions::default()).unwrap()
    }

    #[test]
    fn resized_copy_matches_and_unrelated_image_rejected_across_all_algorithms() {
        let _env_guard = ONNX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let orig = generate_landscape_photo(256, 192);
        let resized = orig.resize_exact(128, 96, FilterType::Lanczos3);
        let unrelated = generate_unrelated_checker_photo(256, 192);

        let orig_path = tmp.path().join("photo_orig.png");
        let resized_path = tmp.path().join("photo_small.jpg");
        let unrelated_path = tmp.path().join("checker.png");

        orig.save(&orig_path).unwrap();
        resized.save(&resized_path).unwrap();
        unrelated.save(&unrelated_path).unwrap();

        let snap = scan_temp_root(tmp.path());
        let cancel = AtomicBool::new(false);
        let platform = MockPlatform::default();

        for hash_type in [
            ImageHashType::PHash,
            ImageHashType::DHash,
            ImageHashType::WHash,
            ImageHashType::Haar,
            ImageHashType::Cnn,
        ] {
            let params = ImageDedupeParams {
                hash_type,
                hash_bits: 256,
                similarity_pct: 90.0,
                flag_corrupt_jpeg: true,
                ..Default::default()
            };
            let report =
                find_image_duplicates(&cancel, &snap, &params, None, &platform, |_| {}).unwrap();
            assert_eq!(
                report.groups.len(),
                1,
                "expected 1 duplicate group for {hash_type:?}, got {:?}",
                report.groups
            );
            let grp = &report.groups[0];
            assert_eq!(grp.kind, DedupeGroupKind::Image);
            assert_eq!(grp.mode, DedupeMode::Image);
            assert_eq!(grp.items.len(), 2);
            let paths: HashSet<&str> = grp.items.iter().map(|i| i.path.as_str()).collect();
            assert!(paths.contains(orig_path.to_str().unwrap()));
            assert!(paths.contains(resized_path.to_str().unwrap()));
            assert!(!paths.contains(unrelated_path.to_str().unwrap()));
            // Keeper must be the higher-res lossless PNG over the resized JPEG.
            assert_eq!(grp.items[0].path, orig_path.to_string_lossy());
            assert!(grp.items[0].is_keeper);
            assert!(grp.items[0].lossless);
            assert!(!grp.items[1].is_keeper);
        }
    }

    #[test]
    fn exif_rotated_copy_matches_after_orientation_normalization() {
        let tmp = TempDir::new().unwrap();
        let upright = generate_landscape_photo(240, 160);
        let upright_path = tmp.path().join("upright.png");
        upright.save(&upright_path).unwrap();

        // Store pixels rotated 270° CW (90° CCW) and tag EXIF Orientation = 6 (90° CW to display).
        let raw_rotated = upright.rotate270();
        let mut raw_jpeg = Vec::new();
        raw_rotated
            .write_to(&mut Cursor::new(&mut raw_jpeg), image::ImageFormat::Jpeg)
            .unwrap();
        let exif_jpeg = inject_minimal_exif_jpeg(&raw_jpeg, 6, "2024:05:10 12:30:00");
        let rotated_path = tmp.path().join("rotated_exif6.jpg");
        fs::write(&rotated_path, exif_jpeg).unwrap();

        let snap = scan_temp_root(tmp.path());
        let cancel = AtomicBool::new(false);
        let report = find_image_duplicates(
            &cancel,
            &snap,
            &ImageDedupeParams::default(),
            None,
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();

        assert_eq!(report.groups.len(), 1);
        let grp = &report.groups[0];
        assert_eq!(grp.items.len(), 2);
        // Both items should report upright oriented dimensions (240x160).
        for item in &grp.items {
            assert_eq!(item.width, Some(240));
            assert_eq!(item.height, Some(160));
        }
        let rot_item = grp
            .items
            .iter()
            .find(|i| i.path == rotated_path.to_string_lossy())
            .unwrap();
        assert_eq!(rot_item.exif_fields, 2);
        assert!(rot_item.exif_timestamp.is_some());
    }

    #[test]
    fn corrupt_truncated_jpeg_is_flagged_and_never_elected_keeper() {
        let tmp = TempDir::new().unwrap();
        let img = generate_landscape_photo(256, 192);
        let mut intact_bytes = Vec::new();
        img.write_to(
            &mut Cursor::new(&mut intact_bytes),
            image::ImageFormat::Jpeg,
        )
        .unwrap();

        // Give the corrupt copy higher resolution/EXIF? No, even if identical pixels and larger size,
        // or even if it is a truncated JPEG missing trailing EOI (0xFF 0xD9).
        let intact_path = tmp.path().join("z_intact.jpg");
        let corrupt_path = tmp.path().join("a_truncated.jpg");
        fs::write(&intact_path, &intact_bytes).unwrap();

        // Chop the final 8 bytes (stripping 0xFF 0xD9 EOI marker).
        let truncated = &intact_bytes[..intact_bytes.len() - 8];
        fs::write(&corrupt_path, truncated).unwrap();

        let snap = scan_temp_root(tmp.path());
        let cancel = AtomicBool::new(false);
        let report = find_image_duplicates(
            &cancel,
            &snap,
            &ImageDedupeParams::default(),
            None,
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();

        assert_eq!(report.groups.len(), 1);
        let grp = &report.groups[0];
        assert_eq!(grp.items.len(), 2);
        assert_eq!(grp.items[0].path, intact_path.to_string_lossy());
        assert!(grp.items[0].is_keeper);
        assert!(!grp.items[0].corrupt);

        assert_eq!(grp.items[1].path, corrupt_path.to_string_lossy());
        assert!(!grp.items[1].is_keeper);
        assert!(grp.items[1].corrupt);
        assert_eq!(
            grp.items[1].defect_reason.as_deref(),
            Some("truncated JPEG (missing EOI)")
        );
    }

    #[test]
    fn bktree_and_vptree_exact_recall() {
        // BK-Tree recall test over 256-bit hashes.
        let mut bk = BkTree::new();
        let mut base = BitHash::new(256);
        for i in (0..256).step_by(3) {
            base.set_bit(i);
        }
        let mut near = base;
        near.words[0] ^= 0b1011; // Hamming distance = 3
        let mut far = base;
        far.words[0] = !far.words[0];
        far.words[1] = !far.words[1]; // Hamming distance = 128

        bk.insert(1, base);
        bk.insert(2, near);
        bk.insert(3, far);

        let bk_hits = bk.query(&base, 5);
        let bk_ids: HashSet<usize> = bk_hits.into_iter().map(|(id, _)| id).collect();
        assert_eq!(bk_ids, HashSet::from([1, 2]));

        // VPTree recall test over normalized f32 vectors.
        let pts = vec![
            (10usize, vec![1.0f32, 0.0, 0.0, 0.0]),
            (20usize, vec![0.99f32, 0.141, 0.0, 0.0]),
            (30usize, vec![0.0f32, 1.0, 0.0, 0.0]),
            (40usize, vec![0.0f32, 0.0, 1.0, 0.0]),
        ];
        let vp = VpTree::build(pts, &l2_distance);
        let query = vec![1.0f32, 0.0, 0.0, 0.0];
        let vp_hits = vp.query(&query, 0.25, &l2_distance);
        let vp_ids: HashSet<usize> = vp_hits.into_iter().map(|(id, _)| id).collect();
        assert_eq!(vp_ids, HashSet::from([10, 20]));
    }

    #[test]
    fn media_signatures_cache_hit_and_invalidate_path_prefix_eviction() {
        let tmp = TempDir::new().unwrap();
        let db = Database::new_unchecked_for_test(&tmp.path().join("db")).unwrap();
        let img_dir = tmp.path().join("photos");
        fs::create_dir_all(&img_dir).unwrap();

        let img = generate_landscape_photo(160, 120);
        let p1 = img_dir.join("a.png");
        let p2 = img_dir.join("b.png");
        img.save(&p1).unwrap();
        img.resize_exact(120, 90, FilterType::Lanczos3)
            .save(&p2)
            .unwrap();

        let snap = scan_temp_root(&img_dir);
        let cancel = AtomicBool::new(false);
        let params = ImageDedupeParams::default();
        let platform = MockPlatform::default();

        // First run hashes files and populates SQLite media_signatures.
        let r1 =
            find_image_duplicates(&cancel, &snap, &params, Some(&db), &platform, |_| {}).unwrap();
        assert_eq!(r1.files_hashed, 2);
        assert_eq!(r1.groups.len(), 1);

        // Second run hits SQLite cache with zero file hashes/reads.
        let r2 =
            find_image_duplicates(&cancel, &snap, &params, Some(&db), &platform, |_| {}).unwrap();
        assert_eq!(r2.files_hashed, 0);
        assert_eq!(r2.groups.len(), 1);

        // Prefix invalidation evicts cached signatures so third run re-hashes.
        let evicted = db
            .invalidate_path_prefix(&img_dir.to_string_lossy())
            .unwrap();
        assert_eq!(evicted, 2);

        let r3 =
            find_image_duplicates(&cancel, &snap, &params, Some(&db), &platform, |_| {}).unwrap();
        assert_eq!(r3.files_hashed, 2);
        assert_eq!(r3.groups.len(), 1);
    }

    #[test]
    fn skips_dsm_internal_directories_during_image_dedupe() {
        let tmp = TempDir::new().unwrap();
        let img = generate_landscape_photo(160, 120);
        let live = tmp.path().join("live.png");
        let eadir = tmp.path().join("@eaDir");
        let synores = tmp.path().join("@SynoResource");
        fs::create_dir_all(&eadir).unwrap();
        fs::create_dir_all(&synores).unwrap();
        img.save(&live).unwrap();
        img.save(eadir.join("thumb.png")).unwrap();
        img.save(synores.join("meta.png")).unwrap();

        let snap = scan_temp_root(tmp.path());
        let cancel = AtomicBool::new(false);
        let report = find_image_duplicates(
            &cancel,
            &snap,
            &ImageDedupeParams::default(),
            None,
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();
        assert!(report.groups.is_empty());
    }

    #[test]
    fn render_oriented_image_preview_rotates_exif_and_resizes_down() {
        let img = generate_landscape_photo(240, 120);
        let mut jpeg_raw = Vec::new();
        img.write_to(&mut Cursor::new(&mut jpeg_raw), image::ImageFormat::Jpeg)
            .unwrap();
        let oriented_jpeg = inject_minimal_exif_jpeg(&jpeg_raw, 6, "2026:12:07 10:00:00");

        let (preview, mime) =
            render_oriented_image_preview(&oriented_jpeg, Path::new("photo.jpg"), 64).unwrap();
        assert_eq!(mime, "image/jpeg");
        let decoded = image::load_from_memory(&preview).unwrap();
        // Original 240x120 rotated 90° clockwise becomes portrait 120x240, resized to max_dim 64 -> 32x64.
        assert_eq!(decoded.width(), 32);
        assert_eq!(decoded.height(), 64);
    }

    #[cfg(feature = "onnx")]
    #[test]
    fn onnx_mobilenetv3_matches_cropped_photo_and_separates_cache_key_from_spatial_hog() {
        let _env_guard = ONNX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let model_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/models/mobilenetv3.onnx")
            .canonicalize()
            .expect("build/models/mobilenetv3.onnx must exist (run scripts/fetch-onnx-model.sh)");
        let _env_restore = OnnxEnvGuard::set(&model_path);

        let caps = crate::video_dedupe::probe_media_capabilities();
        assert!(caps.onnx_model_available);
        assert_eq!(caps.onnx_backend, "mobilenetv3_onnx");
        assert_eq!(
            crate::video_dedupe::probe_onnx_model_path().as_deref(),
            Some(model_path.as_path())
        );

        let tmp = TempDir::new().unwrap();
        let db = Database::new_unchecked_for_test(&tmp.path().join("db")).unwrap();
        let img_dir = tmp.path().join("photos");
        fs::create_dir_all(&img_dir).unwrap();

        let orig = generate_landscape_photo(256, 192);
        let cropped = orig.crop_imm(20, 15, 216, 162);
        let unrelated = generate_unrelated_checker_photo(256, 192);

        let orig_path = img_dir.join("orig.png");
        let cropped_path = img_dir.join("cropped.jpg");
        let unrelated_path = img_dir.join("unrelated.png");

        orig.save(&orig_path).unwrap();
        cropped.save(&cropped_path).unwrap();
        unrelated.save(&unrelated_path).unwrap();

        let snap = scan_temp_root(&img_dir);
        let (_, entries) =
            collect_matching_files(&snap.tree, &img_dir, None, true, false, |_, _| true);
        let orig_entry = entries
            .into_iter()
            .find(|f| f.path == orig_path)
            .expect("orig in snapshot");
        let orig_mtime_ns = combine_mtime_ns(orig_entry.scan_mtime_sec, orig_entry.scan_mtime_nsec);

        // Pre-populate a legacy 128-D spatial-HOG "cnn" row in SQLite to verify zero collision
        // with "cnn_onnx".
        let legacy_blob = encode_signature_blob(
            &ParsedSignature::Cnn(vec![0.1f32; CNN_DIM]),
            &[0u8; THUMB_BYTES],
        );
        let legacy_row = MediaSignatureRow {
            path: orig_path.to_string_lossy().into_owned(),
            mtime_ns: orig_mtime_ns,
            size: orig_entry.scan_size,
            kind: "image".to_string(),
            hash_type: "cnn".to_string(),
            hash_bits: 256,
            signature_blob: legacy_blob,
            width: Some(256),
            height: Some(192),
            duration_ms: None,
            codec: Some("png".to_string()),
            bitrate: None,
            exif_fields: 0,
            exif_timestamp: None,
            corrupt: false,
            corrupt_reason: None,
        };
        db.put_cached_media_signature(&legacy_row).unwrap();

        let cancel = AtomicBool::new(false);
        let params = ImageDedupeParams {
            hash_type: ImageHashType::Cnn,
            hash_bits: 256,
            similarity_pct: 90.0,
            ..Default::default()
        };

        let r1 = find_image_duplicates(
            &cancel,
            &snap,
            &params,
            Some(&db),
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();
        assert_eq!(r1.files_hashed, 3);
        assert_eq!(r1.groups.len(), 1);
        let grp = &r1.groups[0];
        assert_eq!(grp.items.len(), 2);
        let matched: HashSet<&str> = grp.items.iter().map(|i| i.path.as_str()).collect();
        assert!(matched.contains(orig_path.to_str().unwrap()));
        assert!(matched.contains(cropped_path.to_str().unwrap()));
        assert!(!matched.contains(unrelated_path.to_str().unwrap()));

        // Verify "cnn_onnx" row was stored separately and legacy "cnn" row remained untouched.
        let onnx_cached = db
            .get_cached_media_signature(
                &orig_path.to_string_lossy(),
                orig_mtime_ns,
                orig_entry.scan_size,
                "image",
                "cnn_onnx",
                256,
            )
            .unwrap()
            .expect("cnn_onnx row cached");
        assert_eq!(
            onnx_cached.signature_blob.len(),
            10 + 1024 * 4 + THUMB_BYTES
        );
        let legacy_still_there = db
            .get_cached_media_signature(
                &orig_path.to_string_lossy(),
                orig_mtime_ns,
                orig_entry.scan_size,
                "image",
                "cnn",
                256,
            )
            .unwrap();
        assert_eq!(legacy_still_there, Some(legacy_row));

        // Second run hits SQLite "cnn_onnx" cache with zero hashing.
        let r2 = find_image_duplicates(
            &cancel,
            &snap,
            &params,
            Some(&db),
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();
        assert_eq!(r2.files_hashed, 0);
        assert_eq!(r2.groups.len(), 1);
    }

    #[test]
    fn phash_lut_matches_reference_dct_and_4block_cauchy_schwarz_is_exact() {
        let img = generate_landscape_photo(128, 96);
        let luma = img.resize_exact(32, 32, FilterType::Lanczos3).to_luma8();
        let mut thumb = [0u8; THUMB_BYTES];
        thumb.copy_from_slice(luma.as_raw());

        // Compare LUT pHash against naive O(N^2) cos() reference for both 64-bit and 256-bit.
        for bits in [64u16, 256u16] {
            let side = if bits <= 64 { 8 } else { 16 };
            let mut ref_row = [[0.0f64; 32]; 32];
            for (y, ref_row_y) in ref_row.iter_mut().enumerate() {
                for (u, slot) in ref_row_y.iter_mut().enumerate().take(side) {
                    let mut sum = 0.0f64;
                    for x in 0..32 {
                        let angle =
                            std::f64::consts::PI * (u as f64) * (2.0 * (x as f64) + 1.0) / 64.0;
                        sum += f64::from(thumb[y * 32 + x]) * angle.cos();
                    }
                    let alpha = if u == 0 {
                        (1.0 / 32.0f64).sqrt()
                    } else {
                        (2.0 / 32.0f64).sqrt()
                    };
                    *slot = alpha * sum;
                }
            }
            let mut ref_dct = vec![0.0f64; side * side];
            for v in 0..side {
                let alpha_v = if v == 0 {
                    (1.0 / 32.0f64).sqrt()
                } else {
                    (2.0 / 32.0f64).sqrt()
                };
                for u in 0..side {
                    let mut sum = 0.0f64;
                    for (y, ref_row_y) in ref_row.iter().enumerate() {
                        let angle =
                            std::f64::consts::PI * (v as f64) * (2.0 * (y as f64) + 1.0) / 64.0;
                        sum += ref_row_y[u] * angle.cos();
                    }
                    ref_dct[v * side + u] = alpha_v * sum;
                }
            }
            let mut ac: Vec<f64> = ref_dct.iter().skip(1).copied().collect();
            let med = median_f64(&mut ac);
            let mut expected = BitHash::new(bits);
            for (idx, &val) in ref_dct.iter().enumerate().skip(1) {
                if val > med {
                    expected.set_bit(idx);
                }
            }
            let fast = compute_phash(&thumb, bits);
            assert_eq!(fast, expected, "LUT pHash diverged for bits={bits}");
        }

        // Verify 4-block Cauchy-Schwarz upper bound is ALWAYS >= true dot product for 1024-D unit vectors.
        let mut a = vec![0.0f32; 1024];
        let mut b = vec![0.0f32; 1024];
        for i in 0..1024 {
            a[i] = ((i * 37 % 101) as f32 - 50.0) / 50.0;
            b[i] = ((i * 53 % 97) as f32 - 48.0) / 48.0;
        }
        let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in &mut a {
            *x /= na;
        }
        for x in &mut b {
            *x /= nb;
        }
        let exact_dot = dot_product_fast(&a, &b);
        let naive_dot: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        assert!((exact_dot - naive_dot).abs() < 1e-5);
        let bna = compute_4block_norms(&a);
        let bnb = compute_4block_norms(&b);
        let upper = bna[0] * bnb[0] + bna[1] * bnb[1] + bna[2] * bnb[2] + bna[3] * bnb[3];
        assert!(upper + 1e-5 >= exact_dot);
    }

    #[test]
    fn zero_alloc_jpeg_blockiness_flags_blocky_rgb_and_passes_smooth_photo() {
        // Construct a synthetic blocky RGB image with sharp 8-pixel tile jumps and flat interiors.
        let blocky = DynamicImage::ImageRgb8(ImageBuffer::from_fn(96, 64, |x, _y| {
            let block = (x / 8) % 2;
            let v = if block == 0 { 24u8 } else { 220u8 };
            Rgb([v, v, v])
        }));
        // Add slight interior noise (diff ~2) so interior_avg >= 1.0 as real JPEGs have.
        let mut blocky_rgb = blocky.to_rgb8();
        for y in 0..64 {
            for x in 0..96 {
                let p = blocky_rgb.get_pixel_mut(x, y);
                let jitter = if (x + y) % 2 == 0 { 2u8 } else { 0u8 };
                p.0[0] = p.0[0].saturating_add(jitter);
                p.0[1] = p.0[1].saturating_add(jitter);
                p.0[2] = p.0[2].saturating_add(jitter);
            }
        }
        assert!(has_extreme_jpeg_blockiness(&DynamicImage::ImageRgb8(
            blocky_rgb
        )));

        let smooth = generate_landscape_photo(128, 96);
        assert!(!has_extreme_jpeg_blockiness(&smooth));
    }
}
