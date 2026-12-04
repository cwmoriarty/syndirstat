use std::cmp::Ordering;
use std::collections::HashMap;

use crate::models::{ChangedDirectory, ChangedFile, ComparisonResult, ScanSnapshot};
use crate::tree::{NodeId, ScanTree, join_unix_path};

pub const DIFF_TOP_K: usize = 500;

fn u64_to_i64_saturating(v: u64) -> i64 {
    v.min(i64::MAX as u64) as i64
}

fn signed_diff(new: u64, old: u64) -> i64 {
    (i128::from(new) - i128::from(old)).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

struct TopList<T, F> {
    k: usize,
    cmp: F,
    items: Vec<T>,
}

impl<T, F> TopList<T, F>
where
    F: FnMut(&T, &T) -> Ordering,
{
    fn new(k: usize, cmp: F) -> Self {
        Self {
            k,
            cmp,
            items: Vec::new(),
        }
    }

    fn add(&mut self, item: T) {
        if self.k == 0 {
            return;
        }
        self.items.push(item);
        if self.items.len() >= 2 * self.k {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if self.items.len() > self.k {
            self.items.select_nth_unstable_by(self.k, &mut self.cmp);
            self.items.truncate(self.k);
        }
    }

    fn into_vec(mut self) -> Vec<T> {
        self.items.sort_by(&mut self.cmp);
        self.items.truncate(self.k);
        self.items
    }
}

struct DiffAcc {
    created: TopList<ChangedFile, fn(&ChangedFile, &ChangedFile) -> Ordering>,
    deleted: TopList<ChangedFile, fn(&ChangedFile, &ChangedFile) -> Ordering>,
    modified: TopList<ChangedFile, fn(&ChangedFile, &ChangedFile) -> Ordering>,
    growing: TopList<ChangedDirectory, fn(&ChangedDirectory, &ChangedDirectory) -> Ordering>,
    shrinking: TopList<ChangedDirectory, fn(&ChangedDirectory, &ChangedDirectory) -> Ordering>,
    created_count: u64,
    deleted_count: u64,
    modified_count: u64,
    growing_count: u64,
    shrinking_count: u64,
}

fn cmp_created(a: &ChangedFile, b: &ChangedFile) -> Ordering {
    b.size_diff
        .cmp(&a.size_diff)
        .then_with(|| a.path.cmp(&b.path))
}

fn cmp_deleted(a: &ChangedFile, b: &ChangedFile) -> Ordering {
    a.size_diff
        .cmp(&b.size_diff)
        .then_with(|| a.path.cmp(&b.path))
}

fn cmp_modified(a: &ChangedFile, b: &ChangedFile) -> Ordering {
    b.size_diff
        .unsigned_abs()
        .cmp(&a.size_diff.unsigned_abs())
        .then_with(|| a.path.cmp(&b.path))
}

fn cmp_growing(a: &ChangedDirectory, b: &ChangedDirectory) -> Ordering {
    b.size_diff
        .cmp(&a.size_diff)
        .then_with(|| a.path.cmp(&b.path))
}

fn cmp_shrinking(a: &ChangedDirectory, b: &ChangedDirectory) -> Ordering {
    a.size_diff
        .cmp(&b.size_diff)
        .then_with(|| a.path.cmp(&b.path))
}

impl DiffAcc {
    fn new() -> Self {
        Self {
            created: TopList::new(DIFF_TOP_K, cmp_created),
            deleted: TopList::new(DIFF_TOP_K, cmp_deleted),
            modified: TopList::new(DIFF_TOP_K, cmp_modified),
            growing: TopList::new(DIFF_TOP_K, cmp_growing),
            shrinking: TopList::new(DIFF_TOP_K, cmp_shrinking),
            created_count: 0,
            deleted_count: 0,
            modified_count: 0,
            growing_count: 0,
            shrinking_count: 0,
        }
    }

    fn record_file_modified(
        &mut self,
        tree: &ScanTree,
        tc: NodeId,
        old_size: u64,
        old_mtime: i64,
        path: String,
    ) {
        let tc_node = tree.node(tc);
        self.modified_count += 1;
        self.modified.add(ChangedFile {
            path,
            name: tree.name_lossy(tc).into_owned(),
            ext: tree.ext(tc),
            old_size,
            new_size: tc_node.size,
            size_diff: signed_diff(tc_node.size, old_size),
            old_mtime,
            new_mtime: tc_node.mtime,
            change: "modified".to_string(),
        });
    }

    fn record_file_change(&mut self, tree: &ScanTree, id: NodeId, path: String, created: bool) {
        let node = tree.node(id);
        let name = tree.name_lossy(id).into_owned();
        let ext = tree.ext(id);
        let mag = u64_to_i64_saturating(node.size);
        if created {
            self.created_count += 1;
            self.created.add(ChangedFile {
                path,
                name,
                ext,
                old_size: 0,
                new_size: node.size,
                size_diff: mag,
                old_mtime: 0,
                new_mtime: node.mtime,
                change: "created".to_string(),
            });
        } else {
            self.deleted_count += 1;
            self.deleted.add(ChangedFile {
                path,
                name,
                ext,
                old_size: node.size,
                new_size: 0,
                size_diff: -mag,
                old_mtime: node.mtime,
                new_mtime: 0,
                change: "deleted".to_string(),
            });
        }
    }
}

enum DiffWork {
    Pair {
        base_id: NodeId,
        target_id: NodeId,
        path: String,
    },
    Subtree {
        from_target: bool,
        id: NodeId,
        path: String,
    },
}

pub fn diff_snapshots(base: &ScanSnapshot, target: &ScanSnapshot) -> ComparisonResult {
    let mut acc = DiffAcc::new();
    let mut stack = Vec::new();

    match (base.tree.is_empty(), target.tree.is_empty()) {
        (false, false) => stack.push(DiffWork::Pair {
            base_id: base.tree.root_id(),
            target_id: target.tree.root_id(),
            path: target.root_path.clone(),
        }),
        (true, false) => stack.push(DiffWork::Subtree {
            from_target: true,
            id: target.tree.root_id(),
            path: target.root_path.clone(),
        }),
        (false, true) => stack.push(DiffWork::Subtree {
            from_target: false,
            id: base.tree.root_id(),
            path: base.root_path.clone(),
        }),
        (true, true) => {}
    }

    while let Some(work) = stack.pop() {
        match work {
            DiffWork::Subtree {
                from_target,
                id,
                path,
            } => {
                let tree = if from_target {
                    target.tree.as_ref()
                } else {
                    base.tree.as_ref()
                };
                let node = tree.node(id);
                if node.is_dir() {
                    let children = tree.children(id);
                    for &cid in children.iter().rev() {
                        let child_path = join_unix_path(&path, &tree.name_lossy(cid));
                        stack.push(DiffWork::Subtree {
                            from_target,
                            id: cid,
                            path: child_path,
                        });
                    }
                } else {
                    acc.record_file_change(tree, id, path, from_target);
                }
            }
            DiffWork::Pair {
                base_id,
                target_id,
                path,
            } => {
                let base_tree = base.tree.as_ref();
                let target_tree = target.tree.as_ref();
                let b_node = base_tree.node(base_id);
                let t_node = target_tree.node(target_id);

                if !b_node.is_dir() && !t_node.is_dir() {
                    if b_node.size != t_node.size || b_node.mtime != t_node.mtime {
                        acc.record_file_modified(
                            target_tree,
                            target_id,
                            b_node.size,
                            b_node.mtime,
                            path,
                        );
                    }
                    continue;
                }
                if !b_node.is_dir() || !t_node.is_dir() {
                    stack.push(DiffWork::Subtree {
                        from_target: true,
                        id: target_id,
                        path: path.clone(),
                    });
                    stack.push(DiffWork::Subtree {
                        from_target: false,
                        id: base_id,
                        path,
                    });
                    continue;
                }

                let delta = signed_diff(t_node.size, b_node.size);
                if delta != 0 {
                    let cd = ChangedDirectory {
                        path: path.clone(),
                        old_size: b_node.size,
                        new_size: t_node.size,
                        size_diff: delta,
                        old_files: base_tree.dir_counts(base_id).files,
                        new_files: target_tree.dir_counts(target_id).files,
                    };
                    if delta > 0 {
                        acc.growing_count += 1;
                        acc.growing.add(cd);
                    } else {
                        acc.shrinking_count += 1;
                        acc.shrinking.add(cd);
                    }
                }

                let base_children = base_tree.children(base_id);
                let mut base_idx: HashMap<&[u8], NodeId> =
                    HashMap::with_capacity(base_children.len());
                for &bc in base_children {
                    base_idx.insert(base_tree.name_bytes(bc), bc);
                }

                for &tc in target_tree.children(target_id) {
                    let child_path = join_unix_path(&path, &target_tree.name_lossy(tc));
                    match base_idx.remove(target_tree.name_bytes(tc)) {
                        None => stack.push(DiffWork::Subtree {
                            from_target: true,
                            id: tc,
                            path: child_path,
                        }),
                        Some(bc) => {
                            let bc_node = base_tree.node(bc);
                            let tc_node = target_tree.node(tc);
                            match (bc_node.is_dir(), tc_node.is_dir()) {
                                (true, true) => stack.push(DiffWork::Pair {
                                    base_id: bc,
                                    target_id: tc,
                                    path: child_path,
                                }),
                                (false, false) => {
                                    if bc_node.size != tc_node.size
                                        || bc_node.mtime != tc_node.mtime
                                    {
                                        acc.record_file_modified(
                                            target_tree,
                                            tc,
                                            bc_node.size,
                                            bc_node.mtime,
                                            child_path,
                                        );
                                    }
                                }
                                _ => {
                                    stack.push(DiffWork::Subtree {
                                        from_target: true,
                                        id: tc,
                                        path: child_path.clone(),
                                    });
                                    stack.push(DiffWork::Subtree {
                                        from_target: false,
                                        id: bc,
                                        path: child_path,
                                    });
                                }
                            }
                        }
                    }
                }

                for (_, bc) in base_idx {
                    let child_path = join_unix_path(&path, &base_tree.name_lossy(bc));
                    stack.push(DiffWork::Subtree {
                        from_target: false,
                        id: bc,
                        path: child_path,
                    });
                }
            }
        }
    }

    ComparisonResult {
        base_snapshot_id: base.id.clone(),
        base_created_at: base.created_at.clone(),
        target_snapshot_id: target.id.clone(),
        target_created_at: target.created_at.clone(),
        path: target.root_path.clone(),
        net_bytes_diff: signed_diff(target.total_bytes, base.total_bytes),
        net_files_diff: signed_diff(target.total_files, base.total_files),
        created_count: acc.created_count,
        deleted_count: acc.deleted_count,
        modified_count: acc.modified_count,
        growing_count: acc.growing_count,
        shrinking_count: acc.shrinking_count,
        created_files: acc.created.into_vec(),
        deleted_files: acc.deleted.into_vec(),
        modified_files: acc.modified.into_vec(),
        growing_directories: acc.growing.into_vec(),
        shrinking_directories: acc.shrinking.into_vec(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::*;
    use crate::models::BloatReport;
    use crate::tree::{ArenaNode, DirCounts, NodeId, ScanTree, ScanTreeBuilder};

    fn make_snap(
        id: &str,
        root_path: &str,
        total_bytes: u64,
        total_files: u64,
        tree: ScanTree,
    ) -> ScanSnapshot {
        ScanSnapshot {
            id: id.to_string(),
            created_at: "2026-12-03T18:00:00Z".to_string(),
            volume_path: "/volume1".to_string(),
            root_path: root_path.to_string(),
            total_bytes,
            total_allocated: total_bytes,
            total_files,
            total_dirs: 0,
            duration_secs: 0.1,
            recycle_bytes: 0,
            syno_meta_bytes: 0,
            hardlink_saved_bytes: 0,
            inaccessible_dirs: 0,
            access_errors: Vec::new(),
            extensions: Vec::new(),
            volume_info: None,
            btrfs_info: None,
            bloat_report: BloatReport::default(),
            tree: Arc::new(tree),
        }
    }

    fn push_dir(
        b: &mut ScanTreeBuilder,
        parent: NodeId,
        name: &[u8],
        size: u64,
        files: u64,
        dirs: u64,
    ) -> NodeId {
        let id = NodeId(b.nodes.len() as u32);
        let (off, len) = b.push_name(name);
        b.nodes.push(ArenaNode::new(
            true,
            size,
            size,
            0,
            0,
            0,
            u16::MAX,
            off,
            len,
            parent,
            false,
            false,
            false,
            false,
        ));
        b.dir_counts.insert(id.0, DirCounts { files, dirs });
        id
    }

    fn push_file(
        b: &mut ScanTreeBuilder,
        parent: NodeId,
        name: &[u8],
        size: u64,
        mtime: i64,
    ) -> NodeId {
        let id = NodeId(b.nodes.len() as u32);
        let (off, len) = b.push_name(name);
        b.nodes.push(ArenaNode::new(
            false,
            size,
            size,
            mtime,
            0,
            0,
            u16::MAX,
            off,
            len,
            parent,
            false,
            false,
            false,
            false,
        ));
        id
    }

    #[test]
    fn diff_snapshots_detects_created_deleted_modified_and_file_dir_flip() {
        let mut b_base = ScanTreeBuilder::default();
        let root_b = push_dir(&mut b_base, NodeId::NONE, b"v", 30, 4, 1);
        push_file(&mut b_base, root_b, b"keep.txt", 10, 1);
        push_file(&mut b_base, root_b, b"becomes_dir", 5, 1);
        let gone = push_dir(&mut b_base, root_b, b"gone", 15, 2, 0);
        push_file(&mut b_base, gone, b"a", 7, 1);
        push_file(&mut b_base, gone, b"b", 8, 1);
        let base = make_snap("b", "/v", 30, 4, b_base.finish());

        let mut b_target = ScanTreeBuilder::default();
        let root_t = push_dir(&mut b_target, NodeId::NONE, b"v", 22, 2, 1);
        push_file(&mut b_target, root_t, b"keep.txt", 12, 2);
        let becomes = push_dir(&mut b_target, root_t, b"becomes_dir", 10, 1, 0);
        push_file(&mut b_target, becomes, b"inner", 10, 2);
        let target = make_snap("t", "/v", 22, 2, b_target.finish());

        let r = diff_snapshots(&base, &target);
        assert_eq!(r.net_bytes_diff, -8);
        assert_eq!(r.net_files_diff, -2);
        assert_eq!(r.modified_count, 1);
        assert_eq!(r.modified_files[0].path, "/v/keep.txt");
        assert_eq!(r.modified_files[0].size_diff, 2);
        assert_eq!(r.deleted_count, 3);
        assert_eq!(r.deleted_files[0].path, "/v/gone/b");
        assert_eq!(r.deleted_files[0].size_diff, -8);
        assert_eq!(r.created_count, 1);
        assert_eq!(r.created_files[0].path, "/v/becomes_dir/inner");
        assert_eq!(r.shrinking_count, 1);
        assert_eq!(r.shrinking_directories[0].path, "/v");
        assert!(r.growing_directories.is_empty());

        let json = serde_json::to_value(&r).unwrap();
        assert!(json["growing_directories"].is_array());
        assert!(json["shrinking_directories"].is_array());
    }

    #[test]
    fn diff_snapshots_bounds_lists_to_500_with_exact_counts() {
        let n = DIFF_TOP_K * 3 + 7;

        let mut b_base = ScanTreeBuilder::default();
        push_dir(&mut b_base, NodeId::NONE, b"v", 0, 0, 0);
        let base = make_snap("b", "/v", 0, 0, b_base.finish());

        let mut b_target = ScanTreeBuilder::default();
        let root_t = push_dir(&mut b_target, NodeId::NONE, b"v", 0, n as u64, 0);
        let mut total = 0u64;
        for i in 0..n {
            let name = format!("f{i:05}.bin");
            let sz = (i + 1) as u64;
            total += sz;
            push_file(&mut b_target, root_t, name.as_bytes(), sz, 10);
        }
        b_target.nodes[0].size = total;
        let target = make_snap("t", "/v", total, n as u64, b_target.finish());

        let r = diff_snapshots(&base, &target);
        assert_eq!(r.created_count, n as u64);
        assert_eq!(r.created_files.len(), DIFF_TOP_K);
        assert_eq!(r.created_files[0].new_size, n as u64);
        assert_eq!(
            r.created_files[DIFF_TOP_K - 1].new_size,
            (n - DIFF_TOP_K + 1) as u64
        );
    }

    #[test]
    fn diff_snapshots_handles_empty_trees_and_non_utf8_names() {
        let mut b_base = ScanTreeBuilder::default();
        let root_b = push_dir(&mut b_base, NodeId::NONE, b"v", 10, 1, 0);
        push_file(&mut b_base, root_b, b"raw_\xff_name.bin", 10, 1);
        let base = make_snap("b", "/v", 10, 1, b_base.finish());

        let mut b_target = ScanTreeBuilder::default();
        let root_t = push_dir(&mut b_target, NodeId::NONE, b"v", 10, 1, 0);
        push_file(&mut b_target, root_t, b"raw_\xff_name.bin", 10, 1);
        let target = make_snap("t", "/v", 10, 1, b_target.finish());

        let unchanged = diff_snapshots(&base, &target);
        assert_eq!(unchanged.created_count, 0);
        assert_eq!(unchanged.deleted_count, 0);
        assert_eq!(unchanged.modified_count, 0);

        let empty_tree = ScanTree {
            nodes: Vec::new(),
            children_ids: Vec::new(),
            names: Vec::new(),
            devices: Vec::new(),
            dir_counts: HashMap::new(),
            errors: HashMap::new(),
        };
        let empty = make_snap("e", "/v", 0, 0, empty_tree);
        let all_created = diff_snapshots(&empty, &target);
        assert_eq!(all_created.created_count, 1);
        assert_eq!(
            all_created.created_files[0].path,
            "/v/raw_\u{fffd}_name.bin"
        );
    }
}
