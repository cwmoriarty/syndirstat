use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[cfg(target_os = "macos")]
use std::ffi::CStr;

#[cfg(all(unix, any(target_os = "linux", test)))]
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(all(unix, any(target_os = "linux", test)))]
use std::os::unix::ffi::OsStringExt;

use serde::{Deserialize, Serialize};

pub type PoolId = u64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolInfo {
    pub id: PoolId,
    pub mount_path: String,
    pub fs_type: String,
    pub is_rotational: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtentSummary {
    pub first_lba: u64,
    pub physical_non_shared: u64,
    pub shared_bytes: u64,
    pub extent_digest: Option<[u8; 16]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub device: String,
    pub mount_point: PathBuf,
    pub fs_type: String,
}

pub trait PlatformOps: Send + Sync {
    fn pool_for_dev(&self, dev: u64, path: &Path) -> PoolInfo;
    fn inspect_extents(&self, path: &Path, logical_size: u64) -> io::Result<ExtentSummary>;
    /// Fast single-extent LBA lookup used for rotational HDD elevator sorting.
    /// Defaults to `inspect_extents().first_lba`, while `RealPlatform` on Linux issues
    /// a single `FS_IOC_FIEMAP` call with `fm_extent_count = 1`.
    fn first_lba(&self, path: &Path, logical_size: u64) -> io::Result<u64> {
        self.inspect_extents(path, logical_size)
            .map(|summary| summary.first_lba)
    }
    fn dedupe_extents(&self, keeper: &Path, target: &Path, len: u64) -> io::Result<u64>;
    fn mount_points(&self) -> HashSet<PathBuf>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct RealPlatform;

impl PlatformOps for RealPlatform {
    fn pool_for_dev(&self, dev: u64, path: &Path) -> PoolInfo {
        real_pool_for_dev(dev, path)
    }

    fn inspect_extents(&self, path: &Path, logical_size: u64) -> io::Result<ExtentSummary> {
        real_inspect_extents(path, logical_size)
    }

    fn first_lba(&self, path: &Path, logical_size: u64) -> io::Result<u64> {
        real_first_lba(path, logical_size)
    }

    fn dedupe_extents(&self, keeper: &Path, target: &Path, len: u64) -> io::Result<u64> {
        real_dedupe_extents(keeper, target, len)
    }

    fn mount_points(&self) -> HashSet<PathBuf> {
        real_mount_points()
    }
}

#[derive(Debug, Default)]
pub struct MockPlatform {
    rotational: HashMap<u64, bool>,
    pools: HashMap<u64, PoolInfo>,
    extents: HashMap<PathBuf, ExtentSummary>,
    mounts: HashSet<PathBuf>,
    reflink_calls: Mutex<Vec<(PathBuf, PathBuf, u64)>>,
}

impl MockPlatform {
    pub fn with_rotational(mut self, dev: u64, is_rotational: bool) -> Self {
        self.rotational.insert(dev, is_rotational);
        self
    }

    pub fn with_pool(mut self, dev: u64, info: PoolInfo) -> Self {
        self.pools.insert(dev, info);
        self
    }

    pub fn with_extent(mut self, path: impl Into<PathBuf>, summary: ExtentSummary) -> Self {
        self.extents.insert(path.into(), summary);
        self
    }

    pub fn with_mount_point(mut self, path: impl Into<PathBuf>) -> Self {
        self.mounts.insert(path.into());
        self
    }

    pub fn recorded_reflinks(&self) -> Vec<(PathBuf, PathBuf, u64)> {
        self.reflink_calls.lock().expect("lock poisoned").clone()
    }
}

impl PlatformOps for MockPlatform {
    fn pool_for_dev(&self, dev: u64, path: &Path) -> PoolInfo {
        if let Some(info) = self.pools.get(&dev) {
            return info.clone();
        }
        PoolInfo {
            id: dev,
            mount_path: path.to_string_lossy().into_owned(),
            fs_type: "mock".to_string(),
            is_rotational: self.rotational.get(&dev).copied().unwrap_or(false),
        }
    }

    fn inspect_extents(&self, path: &Path, logical_size: u64) -> io::Result<ExtentSummary> {
        if let Some(summary) = self.extents.get(path) {
            return Ok(summary.clone());
        }
        Ok(ExtentSummary {
            first_lba: 0,
            physical_non_shared: logical_size,
            shared_bytes: 0,
            extent_digest: None,
        })
    }

    fn dedupe_extents(&self, keeper: &Path, target: &Path, len: u64) -> io::Result<u64> {
        self.reflink_calls.lock().expect("lock poisoned").push((
            keeper.to_path_buf(),
            target.to_path_buf(),
            len,
        ));
        Ok(len)
    }

    fn mount_points(&self) -> HashSet<PathBuf> {
        self.mounts.clone()
    }
}

pub fn is_network_fstype_name(fs_type: &str) -> bool {
    let lower = fs_type.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "nfs"
            | "nfs4"
            | "smbfs"
            | "smb"
            | "smb2"
            | "smb3"
            | "cifs"
            | "webdav"
            | "davfs"
            | "fuse.davfs"
            | "afpfs"
            | "sshfs"
            | "fuse.sshfs"
            | "fuse.rclone"
    )
}

#[cfg(any(target_os = "linux", test))]
fn unescape_proc_mount_field(raw: &str) -> Vec<u8> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &bytes[i + 1..i + 4];
            if oct.iter().all(|b| (b'0'..=b'7').contains(b)) {
                let val = ((oct[0] - b'0') << 6) | ((oct[1] - b'0') << 3) | (oct[2] - b'0');
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn path_from_escaped_field(raw: &str) -> PathBuf {
    let decoded = unescape_proc_mount_field(raw);
    #[cfg(unix)]
    {
        PathBuf::from(OsString::from_vec(decoded))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(&decoded).into_owned())
    }
}

#[cfg(any(target_os = "linux", test))]
pub fn parse_proc_mounts(contents: &str) -> HashMap<PathBuf, MountEntry> {
    let mut map = HashMap::new();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_ascii_whitespace();
        let (Some(device_raw), Some(mount_raw), Some(fs_type)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let device = String::from_utf8_lossy(&unescape_proc_mount_field(device_raw)).into_owned();
        let mount_point = path_from_escaped_field(mount_raw);
        map.insert(
            mount_point.clone(),
            MountEntry {
                device,
                mount_point,
                fs_type: fs_type.to_string(),
            },
        );
    }
    map
}

fn existing_stat_target(dir: &Path) -> Result<PathBuf, String> {
    for ancestor in dir.ancestors() {
        let probe = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        if probe.exists() {
            return Ok(probe.to_path_buf());
        }
    }
    Err(format!(
        "database directory {} has no existing ancestor",
        dir.display()
    ))
}

fn path_to_cstring(path: &Path) -> Result<CString, String> {
    #[cfg(unix)]
    let bytes = path.as_os_str().as_bytes();
    #[cfg(not(unix))]
    let owned = path.to_string_lossy().into_owned();
    #[cfg(not(unix))]
    let bytes = owned.as_bytes();

    CString::new(bytes).map_err(|e| format!("invalid path {}: {e}", path.display()))
}

#[cfg(unix)]
fn statfs_for_path(path: &Path) -> Result<libc::statfs, String> {
    let c_path = path_to_cstring(path)?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c_path` is a valid NUL-terminated path and `stat` is a valid aligned `statfs` buffer.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return Err(format!(
            "statfs failed for {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `libc::statfs` succeeded and initialized the `statfs` struct.
    Ok(unsafe { stat.assume_init() })
}

#[cfg(any(target_os = "linux", test))]
fn reject_network_mount_from_proc_mounts(
    proc_mounts_contents: &str,
    canonical_target: &Path,
    requested_dir: &Path,
) -> Result<(), String> {
    let mounts = parse_proc_mounts(proc_mounts_contents);
    if let Some(entry) = longest_mount_for_path(&mounts, canonical_target)
        && is_network_fstype_name(&entry.fs_type)
    {
        return Err(format!(
            "refusing to place SQLite database on network filesystem ({}) at {}",
            entry.fs_type,
            requested_dir.display()
        ));
    }
    Ok(())
}

pub fn ensure_local_db_dir(dir: &Path) -> Result<(), String> {
    let target = existing_stat_target(dir)?;

    #[cfg(target_os = "linux")]
    {
        const NFS_SUPER_MAGIC: u64 = 0x6969;
        const SMB_SUPER_MAGIC: u64 = 0x517B;
        const SMB2_MAGIC_NUMBER: u64 = 0xFE53_4D42;
        const CIFS_MAGIC_NUMBER: u64 = 0xFF53_4D42;

        let stat = statfs_for_path(&target)?;
        #[allow(clippy::unnecessary_cast)]
        let f_type = (stat.f_type as u64) & 0xFFFF_FFFF;
        if matches!(
            f_type,
            NFS_SUPER_MAGIC | SMB_SUPER_MAGIC | SMB2_MAGIC_NUMBER | CIFS_MAGIC_NUMBER
        ) {
            return Err(format!(
                "refusing to place SQLite database on network filesystem (f_type=0x{f_type:x}) at {}",
                dir.display()
            ));
        }

        let canonical = std::fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
        if let Ok(contents) = std::fs::read_to_string("/proc/mounts") {
            reject_network_mount_from_proc_mounts(&contents, &canonical, dir)?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        let stat = statfs_for_path(&target)?;
        // SAFETY: `f_fstypename` is a NUL-terminated C string populated by `libc::statfs`.
        let fs_name = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        if is_network_fstype_name(&fs_name) {
            return Err(format!(
                "refusing to place SQLite database on network filesystem ({fs_name}) at {}",
                dir.display()
            ));
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = target;
        Ok(())
    }
}

#[cfg(any(target_os = "linux", test))]
fn linux_dev_major_minor(dev: u64) -> (u32, u32) {
    let major = (((dev >> 8) & 0x0fff) | ((dev >> 32) & !0x0fff)) as u32;
    let minor = ((dev & 0x00ff) | ((dev >> 12) & !0x00ff)) as u32;
    (major, minor)
}

#[cfg(any(target_os = "linux", test))]
fn longest_mount_for_path<'a>(
    mounts: &'a HashMap<PathBuf, MountEntry>,
    path: &Path,
) -> Option<&'a MountEntry> {
    mounts
        .values()
        .filter(|entry| path.starts_with(&entry.mount_point))
        .max_by_key(|entry| entry.mount_point.as_os_str().len())
}

#[cfg(any(target_os = "linux", test))]
fn sysfs_block_is_rotational(block_dir: &Path) -> bool {
    const MAX_DEPTH: usize = 16;
    let mut stack = vec![(block_dir.to_path_buf(), 0usize)];
    let mut visited = HashSet::new();

    while let Some((dir, depth)) = stack.pop() {
        let canonical = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if !visited.insert(canonical.clone()) {
            continue;
        }

        let slaves_dir = canonical.join("slaves");
        let mut pushed_slave = false;
        if depth < MAX_DEPTH
            && let Ok(entries) = std::fs::read_dir(&slaves_dir)
        {
            for entry in entries.flatten() {
                let slave_path = entry.path();
                if slave_path.exists() {
                    stack.push((slave_path, depth + 1));
                    pushed_slave = true;
                }
            }
        }

        if !pushed_slave {
            if let Ok(rot) = std::fs::read_to_string(canonical.join("queue/rotational")) {
                if rot.trim() == "1" {
                    return true;
                }
            } else if canonical.join("partition").exists()
                && let Some(parent) = canonical.parent()
                && let Ok(rot) = std::fs::read_to_string(parent.join("queue/rotational"))
                && rot.trim() == "1"
            {
                return true;
            }
        }
    }

    false
}

#[cfg(target_os = "linux")]
fn real_mount_points() -> HashSet<PathBuf> {
    match std::fs::read_to_string("/proc/mounts") {
        Ok(contents) => parse_proc_mounts(&contents).into_keys().collect(),
        Err(_) => HashSet::new(),
    }
}

#[cfg(not(target_os = "linux"))]
fn real_mount_points() -> HashSet<PathBuf> {
    HashSet::from([PathBuf::from("/")])
}

#[cfg(target_os = "linux")]
fn real_pool_for_dev(dev: u64, path: &Path) -> PoolInfo {
    use std::os::unix::fs::MetadataExt;

    let mounts = std::fs::read_to_string("/proc/mounts")
        .map(|s| parse_proc_mounts(&s))
        .unwrap_or_default();
    let mount_entry = longest_mount_for_path(&mounts, path);
    let mount_path = mount_entry
        .map(|m| m.mount_point.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".to_string());
    let fs_type = mount_entry
        .map(|m| m.fs_type.clone())
        .unwrap_or_else(|| "unknown".to_string());

    // Btrfs subvolumes use synthetic `major == 0` `st_dev`s; resolve backing block device from mount.
    let (pool_id, block_dev) = if let Some(entry) = mount_entry
        && let Ok(meta) = std::fs::metadata(&entry.device)
        && meta.rdev() != 0
    {
        (meta.rdev(), meta.rdev())
    } else {
        (dev, dev)
    };

    let (maj, min) = linux_dev_major_minor(block_dev);
    let sysfs_dir = PathBuf::from(format!("/sys/dev/block/{maj}:{min}"));
    let is_rotational = if maj > 0 && sysfs_dir.exists() {
        sysfs_block_is_rotational(&sysfs_dir)
    } else {
        // When major == 0 (e.g. unresolved Btrfs subvolume) or sysfs is absent,
        // default to conservative rotational single-reader scheduling.
        maj == 0
    };

    PoolInfo {
        id: pool_id,
        mount_path,
        fs_type,
        is_rotational,
    }
}

#[cfg(target_os = "macos")]
fn real_pool_for_dev(dev: u64, path: &Path) -> PoolInfo {
    let (mount_path, fs_type) = match existing_stat_target(path).and_then(|t| statfs_for_path(&t)) {
        Ok(stat) => {
            // SAFETY: `f_mntonname` and `f_fstypename` are NUL-terminated C strings from `statfs`.
            let mnt = unsafe { CStr::from_ptr(stat.f_mntonname.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: `f_fstypename` is a NUL-terminated C string from `statfs`.
            let fst = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            (mnt, fst)
        }
        Err(_) => ("/".to_string(), "unknown".to_string()),
    };

    PoolInfo {
        id: dev,
        mount_path,
        fs_type,
        is_rotational: false,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn real_pool_for_dev(dev: u64, _path: &Path) -> PoolInfo {
    PoolInfo {
        id: dev,
        mount_path: "/".to_string(),
        fs_type: "unknown".to_string(),
        is_rotational: false,
    }
}

#[cfg(any(target_os = "linux", test))]
const FIEMAP_EXTENT_UNKNOWN: u32 = 0x0000_0002;
#[cfg(any(target_os = "linux", test))]
const FIEMAP_EXTENT_DELALLOC: u32 = 0x0000_0004;
#[cfg(any(target_os = "linux", test))]
const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x0000_0200;
#[cfg(any(target_os = "linux", test))]
const FIEMAP_EXTENT_SHARED: u32 = 0x0000_2000;

/// Classifies one Linux `fiemap_extent` into `(counts_for_lba_and_digest, add_shared, add_non_shared)`.
///
/// Delayed-allocation (`DELALLOC` / `UNKNOWN`) and Btrfs inline (`DATA_INLINE`) extents without
/// `FIEMAP_EXTENT_SHARED` still occupy non-shared space even though they have no physical block LBA
/// yet, so they must count toward `physical_non_shared` rather than reporting `0` reclaimable bytes.
#[cfg(any(target_os = "linux", test))]
fn classify_fiemap_extent(fe_flags: u32, fe_physical: u64, fe_length: u64) -> (bool, u64, u64) {
    let is_inline_or_unknown = (fe_flags
        & (FIEMAP_EXTENT_UNKNOWN | FIEMAP_EXTENT_DELALLOC | FIEMAP_EXTENT_DATA_INLINE))
        != 0;
    let has_physical_block = !is_inline_or_unknown && fe_physical > 0;
    if (fe_flags & FIEMAP_EXTENT_SHARED) != 0 {
        (has_physical_block, fe_length, 0)
    } else {
        (has_physical_block, 0, fe_length)
    }
}

#[cfg(target_os = "linux")]
fn real_inspect_extents(path: &Path, logical_size: u64) -> io::Result<ExtentSummary> {
    use std::fs::File;
    use std::os::unix::io::AsRawFd;
    use xxhash_rust::xxh3::Xxh3;

    const FS_IOC_FIEMAP: libc::Ioctl = 0xC020_660Bu32 as libc::Ioctl;
    const FIEMAP_BATCH: usize = 64;
    const FIEMAP_FLAG_SYNC: u32 = 0x0000_0001;
    const FIEMAP_EXTENT_LAST: u32 = 0x0000_0001;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FiemapExtent {
        fe_logical: u64,
        fe_physical: u64,
        fe_length: u64,
        fe_reserved64: [u64; 2],
        fe_flags: u32,
        fe_reserved: [u32; 3],
    }

    #[repr(C)]
    struct Fiemap {
        fm_start: u64,
        fm_length: u64,
        fm_flags: u32,
        fm_mapped_extents: u32,
        fm_extent_count: u32,
        fm_reserved: u32,
        fm_extents: [FiemapExtent; FIEMAP_BATCH],
    }

    const _: () = assert!(std::mem::size_of::<FiemapExtent>() == 56);
    const _: () = assert!(std::mem::size_of::<Fiemap>() == 32 + FIEMAP_BATCH * 56);

    if logical_size == 0 {
        return Ok(ExtentSummary::default());
    }

    let file = File::open(path)?;
    let fd = file.as_raw_fd();

    let mut fm_start: u64 = 0;
    let mut first_lba: u64 = 0;
    let mut physical_non_shared: u64 = 0;
    let mut shared_bytes: u64 = 0;
    let mut hasher = Xxh3::new();
    let mut has_physical_extent = false;
    let mut synced_retry = false;

    loop {
        let mut req = Fiemap {
            fm_start,
            fm_length: u64::MAX - fm_start,
            fm_flags: if synced_retry { FIEMAP_FLAG_SYNC } else { 0 },
            fm_mapped_extents: 0,
            fm_extent_count: FIEMAP_BATCH as u32,
            fm_reserved: 0,
            fm_extents: [FiemapExtent::default(); FIEMAP_BATCH],
        };

        // SAFETY: `fd` is an open file descriptor and `req` is a `#[repr(C)]` `struct fiemap` buffer sized for `FIEMAP_BATCH` extents.
        let rc = unsafe { libc::ioctl(fd, FS_IOC_FIEMAP, &mut req) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.raw_os_error(),
                Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOSYS)
            ) {
                return Ok(ExtentSummary {
                    first_lba: 0,
                    physical_non_shared: logical_size,
                    shared_bytes: 0,
                    extent_digest: None,
                });
            }
            return Err(err);
        }

        let count = req.fm_mapped_extents as usize;
        if count == 0 {
            // Freshly written Linux files may report 0 mapped extents before writeback unless
            // FIEMAP_FLAG_SYNC is passed. Retry once to distinguish unflushed data from sparse holes.
            if fm_start == 0 && !synced_retry {
                synced_retry = true;
                continue;
            }
            break;
        }
        let valid_count = count.min(FIEMAP_BATCH);
        let mut hit_last = false;
        let mut next_start = fm_start;

        for ext in &req.fm_extents[..valid_count] {
            let (has_physical_block, add_shared, add_non_shared) =
                classify_fiemap_extent(ext.fe_flags, ext.fe_physical, ext.fe_length);
            if has_physical_block {
                if first_lba == 0 {
                    first_lba = ext.fe_physical;
                }
                has_physical_extent = true;
                hasher.update(&ext.fe_logical.to_le_bytes());
                hasher.update(&ext.fe_physical.to_le_bytes());
                hasher.update(&ext.fe_length.to_le_bytes());
            }

            shared_bytes = shared_bytes.saturating_add(add_shared);
            physical_non_shared = physical_non_shared.saturating_add(add_non_shared);

            if (ext.fe_flags & FIEMAP_EXTENT_LAST) != 0 {
                hit_last = true;
            }
            next_start = ext.fe_logical.saturating_add(ext.fe_length);
        }

        if hit_last
            || valid_count < FIEMAP_BATCH
            || next_start <= fm_start
            || next_start == u64::MAX
        {
            break;
        }
        fm_start = next_start;
    }

    Ok(ExtentSummary {
        first_lba,
        physical_non_shared,
        shared_bytes,
        extent_digest: has_physical_extent.then(|| hasher.digest128().to_le_bytes()),
    })
}

#[cfg(target_os = "linux")]
fn real_first_lba(path: &Path, logical_size: u64) -> io::Result<u64> {
    use std::fs::File;
    use std::os::unix::io::AsRawFd;

    const FS_IOC_FIEMAP: libc::Ioctl = 0xC020_660Bu32 as libc::Ioctl;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FiemapExtent {
        fe_logical: u64,
        fe_physical: u64,
        fe_length: u64,
        fe_reserved64: [u64; 2],
        fe_flags: u32,
        fe_reserved: [u32; 3],
    }

    #[repr(C)]
    struct FiemapSingle {
        fm_start: u64,
        fm_length: u64,
        fm_flags: u32,
        fm_mapped_extents: u32,
        fm_extent_count: u32,
        fm_reserved: u32,
        fm_extents: [FiemapExtent; 1],
    }

    if logical_size == 0 {
        return Ok(0);
    }

    let file = File::open(path)?;
    let fd = file.as_raw_fd();
    let mut req = FiemapSingle {
        fm_start: 0,
        fm_length: u64::MAX,
        fm_flags: 0,
        fm_mapped_extents: 0,
        fm_extent_count: 1,
        fm_reserved: 0,
        fm_extents: [FiemapExtent::default(); 1],
    };

    // SAFETY: `fd` is an open file descriptor and `req` is a `#[repr(C)]` `struct fiemap` buffer for 1 extent.
    let rc = unsafe { libc::ioctl(fd, FS_IOC_FIEMAP, &mut req) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOSYS)
        ) {
            return Ok(0);
        }
        return Err(err);
    }
    if req.fm_mapped_extents == 0 {
        return Ok(0);
    }
    let ext = req.fm_extents[0];
    let (has_physical_block, _, _) =
        classify_fiemap_extent(ext.fe_flags, ext.fe_physical, ext.fe_length);
    Ok(if has_physical_block {
        ext.fe_physical
    } else {
        0
    })
}

#[cfg(not(target_os = "linux"))]
fn real_inspect_extents(_path: &Path, logical_size: u64) -> io::Result<ExtentSummary> {
    Ok(ExtentSummary {
        first_lba: 0,
        physical_non_shared: logical_size,
        shared_bytes: 0,
        extent_digest: None,
    })
}

#[cfg(not(target_os = "linux"))]
fn real_first_lba(_path: &Path, _logical_size: u64) -> io::Result<u64> {
    Ok(0)
}

/// Opens `path` as a regular file without following symlinks (`O_NOFOLLOW` on Unix)
/// and verifies the opened file descriptor is a regular file via `fstat`.
pub fn open_regular_nofollow(path: &Path, write: bool) -> io::Result<(File, fs::Metadata)> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(write);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path is not a regular file: {}", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();
        // SAFETY: `fd` is a valid open file descriptor owned by `file`.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if (flags & libc::O_NONBLOCK) != 0 {
            // SAFETY: `fd` is a valid open file descriptor and clearing `O_NONBLOCK` restores standard blocking I/O on the verified regular file.
            let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok((file, meta))
}

#[cfg(target_os = "linux")]
fn real_dedupe_extents(keeper: &Path, target: &Path, len: u64) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;

    #[allow(non_upper_case_globals)]
    const FIDEDUPERange: libc::Ioctl = 0xC018_9436u32 as libc::Ioctl;
    const CHUNK_SIZE: u64 = 16 * 1024 * 1024;
    const FILE_DEDUPE_RANGE_DIFFERS: i32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileDedupeRangeInfo {
        dest_fd: i64,
        dest_offset: u64,
        bytes_deduped: u64,
        status: i32,
        reserved: u32,
    }

    #[repr(C)]
    struct FileDedupeRange {
        src_offset: u64,
        src_length: u64,
        dest_count: u16,
        reserved1: u16,
        reserved2: u32,
        info: [FileDedupeRangeInfo; 1],
    }

    const _: () = assert!(std::mem::size_of::<FileDedupeRangeInfo>() == 32);
    const _: () = assert!(std::mem::size_of::<FileDedupeRange>() == 24 + 32);

    if len == 0 {
        return Ok(0);
    }

    let (src_file, src_meta) = open_regular_nofollow(keeper, false)?;
    let (dst_file, dst_meta) = open_regular_nofollow(target, true)?;
    if src_meta.len() != len || dst_meta.len() != len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file length changed before FIDEDUPERange",
        ));
    }
    if (src_meta.dev(), src_meta.ino()) == (dst_meta.dev(), dst_meta.ino()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "keeper and target resolve to the same inode",
        ));
    }
    let src_fd = src_file.as_raw_fd();
    let dst_fd = dst_file.as_raw_fd() as i64;

    let mut offset: u64 = 0;
    let mut total_deduped: u64 = 0;

    while offset < len {
        let chunk_len = (len - offset).min(CHUNK_SIZE);
        let mut req = FileDedupeRange {
            src_offset: offset,
            src_length: chunk_len,
            dest_count: 1,
            reserved1: 0,
            reserved2: 0,
            info: [FileDedupeRangeInfo {
                dest_fd: dst_fd,
                dest_offset: offset,
                bytes_deduped: 0,
                status: 0,
                reserved: 0,
            }],
        };

        // SAFETY: `src_fd` and `dst_fd` are open file descriptors and `req` is a `#[repr(C)]` `file_dedupe_range` with `dest_count = 1` matching `info.len()`.
        let rc = unsafe { libc::ioctl(src_fd, FIDEDUPERange, &mut req) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        let info = req.info[0];
        if info.status == FILE_DEDUPE_RANGE_DIFFERS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file contents differ during FIDEDUPERange",
            ));
        }
        if info.status < 0 {
            return Err(io::Error::from_raw_os_error(-info.status));
        }

        total_deduped = total_deduped.saturating_add(info.bytes_deduped);
        offset = offset.saturating_add(chunk_len);
    }

    Ok(total_deduped)
}

#[cfg(not(target_os = "linux"))]
fn real_dedupe_extents(_keeper: &Path, _target: &Path, _len: u64) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "FIDEDUPERange is only supported on Linux",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_network_fstype_names() {
        assert!(is_network_fstype_name("nfs"));
        assert!(is_network_fstype_name("smbfs"));
        assert!(is_network_fstype_name("cifs"));
        assert!(is_network_fstype_name("webdav"));
        assert!(!is_network_fstype_name("apfs"));
        assert!(!is_network_fstype_name("btrfs"));
    }

    #[test]
    fn ensure_local_db_dir_accepts_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ensure_local_db_dir(dir.path()).is_ok());
    }

    #[test]
    fn ensure_local_db_dir_accepts_nonexistent_child_under_local_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("index").join("sub");
        assert!(ensure_local_db_dir(&nested).is_ok());
    }

    #[test]
    fn ensure_local_db_dir_accepts_relative_nonexistent_dir() {
        assert!(ensure_local_db_dir(Path::new("new_db_dir")).is_ok());
        assert!(ensure_local_db_dir(Path::new("nested/new_db_dir")).is_ok());
    }

    #[test]
    fn reject_network_mount_from_proc_mounts_catches_fuse_network_mounts() {
        let sample = "/dev/root / ext4 rw 0 0\n\
                      /dev/vg1/vol1 /volume1 btrfs rw 0 0\n\
                      user@host:/srv /mnt/ssh fuse.sshfs rw 0 0\n\
                      https://dav.example.com /mnt/dav fuse.davfs rw 0 0\n\
                      remote:bucket /mnt/rclone fuse.rclone rw 0 0\n\
                      https://dav2.example.com /mnt/webdav webdav rw 0 0\n";

        assert!(
            reject_network_mount_from_proc_mounts(
                sample,
                Path::new("/volume1/@syndirstat"),
                Path::new("/volume1/@syndirstat")
            )
            .is_ok()
        );

        for (mount, expected_fs) in [
            ("/mnt/ssh/db", "fuse.sshfs"),
            ("/mnt/dav/db", "fuse.davfs"),
            ("/mnt/rclone/db", "fuse.rclone"),
            ("/mnt/webdav/db", "webdav"),
        ] {
            let err =
                reject_network_mount_from_proc_mounts(sample, Path::new(mount), Path::new(mount))
                    .unwrap_err();
            assert!(
                err.contains(expected_fs),
                "expected {expected_fs} in error: {err}"
            );
        }
    }

    #[test]
    fn linux_mounts_parser_unescapes_octal_spaces() {
        let sample = "/dev/mapper/cachedev_0 /volume1 btrfs rw,relatime,compress=zstd:1 0 0\n\
                      /dev/sdr1 /volumeUSB1/usb\\040share ext4 rw 0 0\n";
        let mounts = parse_proc_mounts(sample);
        assert!(mounts.contains_key(Path::new("/volume1")));
        assert!(mounts.contains_key(Path::new("/volumeUSB1/usb share")));
    }

    #[test]
    fn mock_platform_reports_configured_extents_and_rotational() {
        let extent = ExtentSummary {
            first_lba: 4096,
            physical_non_shared: 128,
            shared_bytes: 64,
            extent_digest: Some([7u8; 16]),
        };
        let mock = MockPlatform::default()
            .with_rotational(42, true)
            .with_extent("/volume1/a.bin", extent.clone())
            .with_mount_point("/volume1");

        assert!(mock.pool_for_dev(42, Path::new("/volume1")).is_rotational);
        assert!(!mock.pool_for_dev(43, Path::new("/volume2")).is_rotational);
        assert_eq!(
            mock.inspect_extents(Path::new("/volume1/a.bin"), 192)
                .unwrap(),
            extent
        );
        assert_eq!(
            mock.dedupe_extents(
                Path::new("/volume1/a.bin"),
                Path::new("/volume1/b.bin"),
                192
            )
            .unwrap(),
            192
        );
        assert_eq!(
            mock.recorded_reflinks(),
            vec![(
                PathBuf::from("/volume1/a.bin"),
                PathBuf::from("/volume1/b.bin"),
                192
            )]
        );
        assert!(mock.mount_points().contains(Path::new("/volume1")));
    }

    #[test]
    fn linux_dev_major_minor_decodes_kernel_dev_t() {
        // 8:16 => (16 & 0xff) | ((8 & 0xfff) << 8) = 0x0810
        assert_eq!(linux_dev_major_minor(0x0810), (8, 16));
        // 259:257 (nvme extended minor >= 256)
        let dev: u64 = ((259u64 & 0x0fff) << 8) | (257u64 & 0xff) | ((257u64 & !0xff) << 12);
        assert_eq!(linux_dev_major_minor(dev), (259, 257));
    }

    #[test]
    fn longest_mount_for_path_picks_nested_mount() {
        let sample = "/dev/root / ext4 rw 0 0\n\
                      /dev/vg1/vol1 /volume1 btrfs rw 0 0\n\
                      /dev/sdr1 /volume1/usb ext4 rw 0 0\n";
        let mounts = parse_proc_mounts(sample);
        let found = longest_mount_for_path(&mounts, Path::new("/volume1/usb/file.mkv")).unwrap();
        assert_eq!(found.mount_point, Path::new("/volume1/usb"));
        assert_eq!(found.fs_type, "ext4");
    }

    #[test]
    fn sysfs_slave_walk_detects_rotational_leaf_and_ssd_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let md = dir.path().join("9:0");
        let sda_queue = md.join("slaves/sda/queue");
        let nvme_queue = dir.path().join("259:0/queue");
        std::fs::create_dir_all(&sda_queue).unwrap();
        std::fs::create_dir_all(&nvme_queue).unwrap();
        std::fs::write(sda_queue.join("rotational"), "1\n").unwrap();
        std::fs::write(nvme_queue.join("rotational"), "0\n").unwrap();

        assert!(sysfs_block_is_rotational(&md));
        assert!(!sysfs_block_is_rotational(&dir.path().join("259:0")));
    }

    #[test]
    fn sysfs_partition_falls_back_to_parent_disk_rotational() {
        let dir = tempfile::tempdir().unwrap();

        // Direct HDD partition: <sys>/devices/.../sda/sda3/{partition} + sda/queue/rotational = 1
        let sda = dir.path().join("devices/sda");
        let sda3 = sda.join("sda3");
        std::fs::create_dir_all(sda.join("queue")).unwrap();
        std::fs::create_dir_all(&sda3).unwrap();
        std::fs::write(sda.join("queue/rotational"), "1\n").unwrap();
        std::fs::write(sda3.join("partition"), "3\n").unwrap();
        assert!(sysfs_block_is_rotational(&sda3));

        // Direct NVMe partition: nvme0n1/nvme0n1p1/{partition} + nvme0n1/queue/rotational = 0
        let nvme = dir.path().join("devices/nvme0n1");
        let nvme_p1 = nvme.join("nvme0n1p1");
        std::fs::create_dir_all(nvme.join("queue")).unwrap();
        std::fs::create_dir_all(&nvme_p1).unwrap();
        std::fs::write(nvme.join("queue/rotational"), "0\n").unwrap();
        std::fs::write(nvme_p1.join("partition"), "1\n").unwrap();
        assert!(!sysfs_block_is_rotational(&nvme_p1));

        // MDADM/LVM array backed by symlinked partition slave: md2/slaves/sda5 -> ../../devices/sda/sda5
        #[cfg(unix)]
        {
            let sda5 = sda.join("sda5");
            std::fs::create_dir_all(&sda5).unwrap();
            std::fs::write(sda5.join("partition"), "5\n").unwrap();

            let md2 = dir.path().join("block/md2");
            std::fs::create_dir_all(md2.join("slaves")).unwrap();
            std::os::unix::fs::symlink(&sda5, md2.join("slaves/sda5")).unwrap();
            assert!(sysfs_block_is_rotational(&md2));

            let dev_symlink = dir.path().join("dev_block_8_5");
            std::os::unix::fs::symlink(&sda5, &dev_symlink).unwrap();
            assert!(sysfs_block_is_rotational(&dev_symlink));
        }
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_nofollow_rejects_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real_file = dir.path().join("real.txt");
        let link_file = dir.path().join("link.txt");
        std::fs::write(&real_file, b"hello").unwrap();
        std::os::unix::fs::symlink(&real_file, &link_file).unwrap();

        let err = open_regular_nofollow(&link_file, false).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::NotFound);

        let dir_err = open_regular_nofollow(dir.path(), false).unwrap_err();
        assert_eq!(dir_err.kind(), io::ErrorKind::InvalidInput);

        let (_file, meta) = open_regular_nofollow(&real_file, false).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.len(), 5);
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_nofollow_rejects_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.fifo");
        let c_fifo = path_to_cstring(&fifo).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path for creating a temporary test FIFO.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());

        let err = open_regular_nofollow(&fifo, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn classify_fiemap_extent_counts_delalloc_and_inline_as_non_shared() {
        assert_eq!(
            classify_fiemap_extent(FIEMAP_EXTENT_UNKNOWN | FIEMAP_EXTENT_DELALLOC, 0, 131_072),
            (false, 0, 131_072)
        );
        assert_eq!(
            classify_fiemap_extent(FIEMAP_EXTENT_DATA_INLINE, 0, 2048),
            (false, 0, 2048)
        );
        assert_eq!(
            classify_fiemap_extent(FIEMAP_EXTENT_SHARED, 4096, 65_536),
            (true, 65_536, 0)
        );
        assert_eq!(classify_fiemap_extent(0, 8192, 65_536), (true, 0, 65_536));
    }
}
