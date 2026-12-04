use std::collections::HashMap;

use crate::models::{BloatCategory, BloatEntry, BloatReport};

const MAX_BLOAT_PATHS_PER_CATEGORY: usize = 32;

pub fn classify_bloat_dir(name: &str) -> Option<BloatCategory> {
    match name {
        "@synologydrive" => Some(BloatCategory::SynologyDrive),
        "#recycle" => Some(BloatCategory::RecycleBin),
        "@eaDir" | "@syno_ea" => Some(BloatCategory::SynoMetadata),
        "@docker" => Some(BloatCategory::Docker),
        "#snapshot" | "@sharesnap" => Some(BloatCategory::Snapshots),
        _ => None,
    }
}

pub fn is_dsm_system_or_bloat_dir(name: &str) -> bool {
    name.starts_with('@') || name == "#recycle" || name == "#snapshot"
}

#[derive(Debug, Default)]
struct CategoryAcc {
    logical_bytes: u64,
    allocated_bytes: u64,
    file_count: u64,
    paths: Vec<(u64, u64, String)>,
}

#[derive(Debug, Default)]
pub(crate) struct BloatAccumulator {
    categories: HashMap<BloatCategory, CategoryAcc>,
}

impl BloatAccumulator {
    pub fn record_dir_root(
        &mut self,
        cat: BloatCategory,
        path: String,
        logical: u64,
        allocated: u64,
        files: u64,
    ) {
        let entry = self.categories.entry(cat).or_default();
        entry.logical_bytes = entry.logical_bytes.saturating_add(logical);
        entry.allocated_bytes = entry.allocated_bytes.saturating_add(allocated);
        entry.file_count = entry.file_count.saturating_add(files);
        entry.paths.push((allocated, logical, path));
    }

    pub fn finish(self, stale_bytes: u64, stale_files: u64, stale_access_days: u32) -> BloatReport {
        let mut entries = Vec::with_capacity(self.categories.len());
        for (category, mut acc) in self.categories {
            acc.paths.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            acc.paths.truncate(MAX_BLOAT_PATHS_PER_CATEGORY);
            let paths = acc.paths.into_iter().map(|(_, _, p)| p).collect();
            entries.push(BloatEntry {
                category,
                logical_bytes: acc.logical_bytes,
                allocated_bytes: acc.allocated_bytes,
                file_count: acc.file_count,
                paths,
            });
        }
        entries.sort_by(|a, b| {
            b.allocated_bytes
                .cmp(&a.allocated_bytes)
                .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
                .then_with(|| a.category.cmp(&b.category))
        });

        BloatReport {
            entries,
            stale_bytes,
            stale_files,
            stale_access_days,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_all_five_bloat_categories() {
        assert_eq!(
            classify_bloat_dir("@synologydrive"),
            Some(BloatCategory::SynologyDrive)
        );
        assert_eq!(
            classify_bloat_dir("#recycle"),
            Some(BloatCategory::RecycleBin)
        );
        assert_eq!(
            classify_bloat_dir("@eaDir"),
            Some(BloatCategory::SynoMetadata)
        );
        assert_eq!(
            classify_bloat_dir("@syno_ea"),
            Some(BloatCategory::SynoMetadata)
        );
        assert_eq!(classify_bloat_dir("@docker"), Some(BloatCategory::Docker));
        assert_eq!(
            classify_bloat_dir("#snapshot"),
            Some(BloatCategory::Snapshots)
        );
        assert_eq!(
            classify_bloat_dir("@sharesnap"),
            Some(BloatCategory::Snapshots)
        );
        assert_eq!(classify_bloat_dir("photos"), None);
    }

    #[test]
    fn identifies_dsm_system_and_bloat_dirs() {
        assert!(is_dsm_system_or_bloat_dir("@appstore"));
        assert!(is_dsm_system_or_bloat_dir("@synologydrive"));
        assert!(is_dsm_system_or_bloat_dir("#recycle"));
        assert!(is_dsm_system_or_bloat_dir("#snapshot"));
        assert!(!is_dsm_system_or_bloat_dir("media"));
    }
}
