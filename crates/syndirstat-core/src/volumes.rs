use std::path::{Component, Path, PathBuf};

use crate::models::{BtrfsInfo, SharedFolder, VolumeInfo};
use crate::platform::{PlatformOps, parse_proc_mounts};

pub fn discover_volumes(_platform: &dyn PlatformOps) -> Vec<VolumeInfo> {
    let mut volumes = Vec::new();
    let syno_os = is_synology_os();

    for i in 1..=32 {
        let vol_path = PathBuf::from(format!("/volume{i}"));
        if vol_path.is_dir() {
            volumes.push(inspect_volume(
                &vol_path,
                &format!("Volume {i}"),
                true,
                true,
            ));
        }
    }

    for i in 1..=8 {
        let vol_path = PathBuf::from(format!("/volumeUSB{i}"));
        if vol_path.is_dir() {
            volumes.push(inspect_volume(&vol_path, &format!("USB {i}"), true, true));
        }
    }

    if volumes.is_empty() {
        let mac_data = Path::new("/System/Volumes/Data");
        if mac_data.is_dir() {
            volumes.push(inspect_volume(mac_data, "Data Volume", syno_os, false));
        }

        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
            && home.is_dir()
        {
            let base = home
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "home".to_string());
            volumes.push(inspect_volume(
                &home,
                &format!("Home ({base})"),
                syno_os,
                false,
            ));
        }

        volumes.push(inspect_volume(Path::new("/"), "Root (/)", syno_os, false));
    }

    volumes
}

pub fn get_volume_capacity(path: &Path, _platform: &dyn PlatformOps) -> VolumeInfo {
    let clean = lexical_clean(path);
    let name = clean
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".to_string());
    inspect_volume(&clean, &name, is_synology_os(), false)
}

pub fn is_synology_os() -> bool {
    Path::new("/etc/synoinfo.conf").exists() || Path::new("/usr/syno").exists()
}

pub fn is_mount_root(path: &Path, platform: &dyn PlatformOps) -> bool {
    let clean = lexical_clean(path);
    if clean == Path::new("/") {
        return true;
    }

    let mounts = platform.mount_points();
    if mounts.contains(&clean) {
        return true;
    }

    #[cfg(unix)]
    {
        let should_fallback_dev = mounts.is_empty()
            || (cfg!(not(target_os = "linux"))
                && mounts.len() == 1
                && mounts.contains(Path::new("/")));
        if should_fallback_dev {
            use std::os::unix::fs::MetadataExt;
            if let (Ok(st), Some(parent)) = (std::fs::metadata(&clean), clean.parent())
                && let Ok(parent_st) = std::fs::metadata(parent)
            {
                return st.dev() != parent_st.dev();
            }
        }
    }

    false
}

pub fn inspect_btrfs(
    target_path: &Path,
    vol_info: Option<&VolumeInfo>,
    scanned_allocated: u64,
    platform: &dyn PlatformOps,
) -> BtrfsInfo {
    let target_is_mount = is_mount_root(target_path, platform);
    #[cfg(target_os = "linux")]
    let mounts_contents = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    #[cfg(not(target_os = "linux"))]
    let mounts_contents = String::new();

    inspect_btrfs_from_mounts(
        target_path,
        &mounts_contents,
        vol_info,
        scanned_allocated,
        target_is_mount,
    )
}

pub fn inspect_btrfs_from_mounts(
    target_path: &Path,
    mounts_contents: &str,
    vol_info: Option<&VolumeInfo>,
    scanned_allocated: u64,
    target_is_mount_root: bool,
) -> BtrfsInfo {
    let clean_target = lexical_clean(target_path);
    let mut info = BtrfsInfo::default();

    let mut best_len: Option<usize> = None;
    let mut best_fs = String::new();
    let mut best_mount = String::new();
    let mut best_opts = String::new();

    for line in mounts_contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_ascii_whitespace();
        let (Some(_device), Some(mount_raw), Some(fs_type), Some(opts)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let mount_point = unescape_mount_spaces(mount_raw);
        let mount_path = Path::new(&mount_point);
        if clean_target == mount_path || mount_point == "/" || clean_target.starts_with(mount_path)
        {
            let mlen = mount_point.len();
            if best_len.is_none_or(|cur| mlen > cur) {
                best_len = Some(mlen);
                best_mount = mount_point;
                best_fs = fs_type.to_string();
                best_opts = opts.to_string();
            }
        }
    }

    if best_len.is_some() {
        info.mount_point = best_mount;
        info.mount_options = best_opts.clone();
        if best_fs.eq_ignore_ascii_case("btrfs") {
            info.is_btrfs = true;
            info.compression = "none".to_string();
            for opt in best_opts.split(',') {
                if let Some(val) = opt.strip_prefix("compress-force=") {
                    info.compression = val.to_string();
                } else if let Some(val) = opt.strip_prefix("compress=") {
                    info.compression = val.to_string();
                } else if opt == "compress" {
                    info.compression = "zlib".to_string();
                } else if let Some(val) = opt.strip_prefix("subvol=") {
                    info.subvolume = val.to_string();
                }
            }
        }
    }

    if let Some(vol) = vol_info
        && vol.used_bytes > 0
        && target_is_mount_root
        && vol.used_bytes > scanned_allocated
    {
        info.unaccounted_gap = vol.used_bytes - scanned_allocated;
    }

    info
}

pub fn extract_volume_root(path: &Path) -> String {
    let clean = lexical_clean(path);
    let mut comps = clean.components();
    if let Some(Component::RootDir) = comps.next()
        && let Some(Component::Normal(first)) = comps.next()
    {
        let s = first.to_string_lossy();
        if s.starts_with("volume") {
            return format!("/{s}");
        }
    }
    "/".to_string()
}

fn inspect_volume(
    mount_path: &Path,
    name: &str,
    is_syno: bool,
    include_shares: bool,
) -> VolumeInfo {
    let clean = lexical_clean(mount_path);
    let clean_str = clean.to_string_lossy().into_owned();
    let id = clean
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".to_string());

    let mut info = VolumeInfo {
        id,
        name: name.to_string(),
        mount_path: clean_str.clone(),
        total_bytes: 0,
        used_bytes: 0,
        free_bytes: 0,
        percent_used: 0.0,
        filesystem_type: "unknown".to_string(),
        is_synology: is_syno,
        shares: Vec::new(),
    };

    if let Some(fs_stats) = stat_volume_fs(&clean) {
        info.total_bytes = fs_stats.total_bytes;
        info.used_bytes = fs_stats.used_bytes;
        info.free_bytes = fs_stats.free_bytes;
        info.percent_used = fs_stats.percent_used;
        info.filesystem_type = fs_stats.filesystem_type;
    }

    if include_shares
        && (is_syno || clean_str.starts_with("/volume"))
        && let Ok(entries) = std::fs::read_dir(&clean)
    {
        let mut shares = Vec::new();
        for entry in entries.flatten() {
            if let Ok(ft) = entry.file_type()
                && ft.is_dir()
            {
                let share_name = entry.file_name().to_string_lossy().into_owned();
                if !share_name.starts_with('@') {
                    let is_recycle = share_name == "#recycle";
                    shares.push(SharedFolder {
                        name: share_name,
                        path: entry.path().to_string_lossy().into_owned(),
                        is_recycle,
                    });
                }
            }
        }
        shares.sort_by(|a, b| a.name.cmp(&b.name));
        info.shares = shares;
    }

    info
}

struct FsStats {
    total_bytes: u64,
    used_bytes: u64,
    free_bytes: u64,
    percent_used: f64,
    filesystem_type: String,
}

#[cfg(unix)]
fn stat_volume_fs(path: &Path) -> Option<FsStats> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c_path` is a valid NUL-terminated path and `stat` is a valid aligned `statfs` buffer.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `libc::statfs` succeeded and initialized `stat`.
    let stat = unsafe { stat.assume_init() };

    #[cfg(target_os = "macos")]
    #[allow(clippy::unnecessary_cast)]
    let (block_size, fs_type) = {
        use std::ffi::CStr;
        let bsize = (stat.f_bsize as u64).max(1);
        // SAFETY: `f_fstypename` is a NUL-terminated C string populated by `libc::statfs`.
        let fst = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        (
            bsize,
            if fst.is_empty() {
                "unknown".to_string()
            } else {
                fst
            },
        )
    };

    #[cfg(target_os = "linux")]
    #[allow(clippy::unnecessary_cast)]
    let (block_size, fs_type) = {
        let raw_bsize = if stat.f_frsize > 0 {
            stat.f_frsize
        } else {
            stat.f_bsize
        };
        let bsize = (raw_bsize as u64).max(1);
        let fst = detect_fstype_from_proc(path);
        (bsize, fst)
    };

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[allow(clippy::unnecessary_cast)]
    let (block_size, fs_type) = ((stat.f_bsize as u64).max(1), "unknown".to_string());

    #[allow(clippy::unnecessary_cast)]
    let blocks = stat.f_blocks as u64;
    #[allow(clippy::unnecessary_cast)]
    let bfree = stat.f_bfree as u64;
    #[allow(clippy::unnecessary_cast)]
    let bavail = stat.f_bavail as u64;

    let total_bytes = blocks.saturating_mul(block_size);
    let free_bytes = bavail.saturating_mul(block_size);
    let used_bytes = blocks.saturating_sub(bfree).saturating_mul(block_size);

    let usable = used_bytes.saturating_add(free_bytes);
    let mut percent_used = if usable > 0 {
        (used_bytes as f64 / usable as f64) * 100.0
    } else if total_bytes > 0 {
        (used_bytes as f64 / total_bytes as f64) * 100.0
    } else {
        0.0
    };
    if percent_used > 100.0 {
        percent_used = 100.0;
    }

    Some(FsStats {
        total_bytes,
        used_bytes,
        free_bytes,
        percent_used,
        filesystem_type: fs_type,
    })
}

#[cfg(not(unix))]
fn stat_volume_fs(_path: &Path) -> Option<FsStats> {
    None
}

#[cfg(target_os = "linux")]
fn detect_fstype_from_proc(path: &Path) -> String {
    let Ok(contents) = std::fs::read_to_string("/proc/mounts") else {
        return "unknown".to_string();
    };
    let mounts = parse_proc_mounts(&contents);
    mounts
        .values()
        .filter(|entry| path.starts_with(&entry.mount_point))
        .max_by_key(|entry| entry.mount_point.as_os_str().len())
        .map(|entry| entry.fs_type.clone())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
fn _keep_parse_proc_mounts_referenced() {
    let _ = parse_proc_mounts("");
}

fn unescape_mount_spaces(raw: &str) -> String {
    raw.replace("\\040", " ")
}

pub(crate) fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::RealPlatform;

    #[test]
    fn parses_btrfs_mount_options_and_gap() {
        let mounts = "/dev/mapper/cachedev_0 /volume1 btrfs rw,relatime,compress=zstd:1,subvol=/@volume1 0 0\n";
        let vol = VolumeInfo {
            id: "volume1".to_string(),
            name: "Volume 1".to_string(),
            mount_path: "/volume1".to_string(),
            total_bytes: 1_000_000,
            used_bytes: 600_000,
            free_bytes: 400_000,
            percent_used: 60.0,
            filesystem_type: "btrfs".to_string(),
            is_synology: true,
            shares: Vec::new(),
        };
        let info =
            inspect_btrfs_from_mounts(Path::new("/volume1"), mounts, Some(&vol), 450_000, true);
        assert!(info.is_btrfs);
        assert_eq!(info.mount_point, "/volume1");
        assert_eq!(info.compression, "zstd:1");
        assert_eq!(info.subvolume, "/@volume1");
        assert_eq!(info.unaccounted_gap, 150_000);
    }

    #[test]
    fn extracts_synology_volume_roots() {
        assert_eq!(
            extract_volume_root(Path::new("/volume1/media/movies")),
            "/volume1"
        );
        assert_eq!(
            extract_volume_root(Path::new("/volumeUSB1/share")),
            "/volumeUSB1"
        );
        assert_eq!(extract_volume_root(Path::new("/Users/cwm/data")), "/");
    }

    #[test]
    fn discovers_volumes_on_host_with_valid_capacity() {
        let vols = discover_volumes(&RealPlatform);
        assert!(!vols.is_empty());
        let cap = get_volume_capacity(Path::new("/"), &RealPlatform);
        assert!(cap.total_bytes > 0);
        assert_ne!(cap.filesystem_type, "");
    }
}
