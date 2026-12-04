use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::models::ShareSize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u32);

impl NodeId {
    pub const NONE: Self = Self(u32::MAX);
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirCounts {
    pub files: u64,
    pub dirs: u64,
}

const CHILD_COUNT_MASK: u32 = (1 << 26) - 1;
const FLAG_IS_DIR: u32 = 1 << 26;
const FLAG_IS_RECYCLE: u32 = 1 << 27;
const FLAG_IS_SYNO_META: u32 = 1 << 28;
const FLAG_HAS_SKIPPED_CHILDREN: u32 = 1 << 29;
const FLAG_HAS_ERROR: u32 = 1 << 30;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ArenaNode {
    pub size: u64,
    pub allocated: u64,
    pub mtime: i64,
    pub ino: u64,
    pub name_off: u32,
    pub first_child: u32,
    pub parent: u32,
    child_count_flags: u32,
    pub mtime_nsec: u32,
    pub name_len: u16,
    pub dev_idx: u16,
}

const _: () = assert!(std::mem::size_of::<ArenaNode>() <= 56);

impl ArenaNode {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        is_dir: bool,
        size: u64,
        allocated: u64,
        mtime: i64,
        mtime_nsec: u32,
        ino: u64,
        dev_idx: u16,
        name_off: u32,
        name_len: u16,
        parent: NodeId,
        is_recycle: bool,
        is_syno_meta: bool,
        has_skipped_children: bool,
        has_error: bool,
    ) -> Self {
        let mut flags = 0u32;
        if is_dir {
            flags |= FLAG_IS_DIR;
        }
        if is_recycle {
            flags |= FLAG_IS_RECYCLE;
        }
        if is_syno_meta {
            flags |= FLAG_IS_SYNO_META;
        }
        if has_skipped_children {
            flags |= FLAG_HAS_SKIPPED_CHILDREN;
        }
        if has_error {
            flags |= FLAG_HAS_ERROR;
        }
        Self {
            size,
            allocated,
            mtime,
            ino,
            name_off,
            first_child: 0,
            parent: parent.0,
            child_count_flags: flags,
            mtime_nsec,
            name_len,
            dev_idx,
        }
    }

    pub fn is_dir(&self) -> bool {
        (self.child_count_flags & FLAG_IS_DIR) != 0
    }

    pub fn is_recycle(&self) -> bool {
        (self.child_count_flags & FLAG_IS_RECYCLE) != 0
    }

    pub fn is_syno_meta(&self) -> bool {
        (self.child_count_flags & FLAG_IS_SYNO_META) != 0
    }

    pub fn has_skipped_children(&self) -> bool {
        (self.child_count_flags & FLAG_HAS_SKIPPED_CHILDREN) != 0
    }

    pub fn set_has_skipped_children(&mut self, skipped: bool) {
        if skipped {
            self.child_count_flags |= FLAG_HAS_SKIPPED_CHILDREN;
        } else {
            self.child_count_flags &= !FLAG_HAS_SKIPPED_CHILDREN;
        }
    }

    pub fn has_error(&self) -> bool {
        (self.child_count_flags & FLAG_HAS_ERROR) != 0
    }

    pub fn set_has_error(&mut self, has_error: bool) {
        if has_error {
            self.child_count_flags |= FLAG_HAS_ERROR;
        } else {
            self.child_count_flags &= !FLAG_HAS_ERROR;
        }
    }

    pub fn child_count(&self) -> u32 {
        self.child_count_flags & CHILD_COUNT_MASK
    }

    pub fn set_child_range(&mut self, first_child: u32, child_count: u32) {
        self.first_child = first_child;
        let flags = self.child_count_flags & !CHILD_COUNT_MASK;
        self.child_count_flags = flags | (child_count & CHILD_COUNT_MASK);
    }

    pub fn parent(&self) -> Option<NodeId> {
        if self.parent == NodeId::NONE.0 {
            None
        } else {
            Some(NodeId(self.parent))
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScanTree {
    pub(crate) nodes: Vec<ArenaNode>,
    pub(crate) children_ids: Vec<NodeId>,
    pub(crate) names: Vec<u8>,
    pub(crate) devices: Vec<u64>,
    pub(crate) dir_counts: HashMap<u32, DirCounts>,
    pub(crate) errors: HashMap<u32, String>,
}

impl ScanTree {
    pub fn root_id(&self) -> NodeId {
        NodeId(0)
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn node(&self, id: NodeId) -> &ArenaNode {
        &self.nodes[id.0 as usize]
    }

    pub fn get(&self, id: NodeId) -> Option<&ArenaNode> {
        self.nodes.get(id.0 as usize)
    }

    pub fn name_bytes(&self, id: NodeId) -> &[u8] {
        let n = &self.nodes[id.0 as usize];
        let start = n.name_off as usize;
        let end = start + n.name_len as usize;
        &self.names[start..end]
    }

    pub fn name_lossy(&self, id: NodeId) -> Cow<'_, str> {
        String::from_utf8_lossy(self.name_bytes(id))
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        let n = &self.nodes[id.0 as usize];
        let start = n.first_child as usize;
        let count = n.child_count() as usize;
        &self.children_ids[start..start + count]
    }

    pub fn node_os_path(&self, id: NodeId, root: &Path) -> PathBuf {
        let mut chain = Vec::new();
        let mut cur = id;
        while let Some(node) = self.nodes.get(cur.0 as usize) {
            if cur == self.root_id() || node.parent == NodeId::NONE.0 {
                break;
            }
            chain.push(cur);
            cur = NodeId(node.parent);
        }

        let mut path = root.to_path_buf();
        for nid in chain.into_iter().rev() {
            #[cfg(unix)]
            {
                use std::ffi::OsStr;
                use std::os::unix::ffi::OsStrExt;
                path.push(OsStr::from_bytes(self.name_bytes(nid)));
            }
            #[cfg(not(unix))]
            {
                path.push(self.name_lossy(nid).as_ref());
            }
        }
        path
    }

    pub fn dev(&self, id: NodeId) -> Option<u64> {
        let idx = self.nodes[id.0 as usize].dev_idx;
        if idx == u16::MAX {
            None
        } else {
            self.devices.get(idx as usize).copied()
        }
    }

    pub fn dir_counts(&self, id: NodeId) -> DirCounts {
        self.dir_counts.get(&id.0).copied().unwrap_or_default()
    }

    pub fn node_error(&self, id: NodeId) -> Option<&str> {
        self.errors.get(&id.0).map(String::as_str)
    }

    pub fn ext(&self, id: NodeId) -> String {
        if self.nodes[id.0 as usize].is_dir() {
            String::new()
        } else {
            extract_extension(&self.name_lossy(id))
        }
    }

    pub fn top_children(&self, max_count: usize) -> Vec<ShareSize> {
        if self.is_empty() || max_count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(max_count);
        for &cid in self.children(self.root_id()) {
            let child = self.node(cid);
            if !child.is_dir() || child.size == 0 {
                continue;
            }
            out.push(ShareSize {
                name: self.name_lossy(cid).into_owned(),
                size: child.size,
                allocated: child.allocated,
            });
            if out.len() >= max_count {
                break;
            }
        }
        out
    }
}

#[derive(Debug, Default)]
pub(crate) struct ScanTreeBuilder {
    pub nodes: Vec<ArenaNode>,
    pub names: Vec<u8>,
    pub devices: Vec<u64>,
    dev_map: HashMap<u64, u16>,
    pub dir_counts: HashMap<u32, DirCounts>,
    pub errors: HashMap<u32, String>,
}

impl ScanTreeBuilder {
    pub fn intern_device(&mut self, dev: Option<u64>) -> u16 {
        let Some(dev) = dev else {
            return u16::MAX;
        };
        if let Some(&idx) = self.dev_map.get(&dev) {
            return idx;
        }
        if self.devices.len() >= u16::MAX as usize {
            return u16::MAX;
        }
        let idx = self.devices.len() as u16;
        self.devices.push(dev);
        self.dev_map.insert(dev, idx);
        idx
    }

    pub fn push_name(&mut self, bytes: &[u8]) -> (u32, u16) {
        let clamped_len = bytes.len().min(u16::MAX as usize);
        let off = self.names.len() as u32;
        self.names.extend_from_slice(&bytes[..clamped_len]);
        (off, clamped_len as u16)
    }

    pub fn push_placeholder(&mut self, parent: NodeId) -> NodeId {
        let id = NodeId(self.nodes.len() as u32);
        self.nodes.push(ArenaNode::new(
            false,
            0,
            0,
            0,
            0,
            0,
            u16::MAX,
            0,
            0,
            parent,
            false,
            false,
            false,
            false,
        ));
        id
    }

    pub fn finish(mut self) -> ScanTree {
        let n = self.nodes.len();
        let mut counts = vec![0u32; n];
        for node in &self.nodes {
            if node.parent != NodeId::NONE.0 && (node.parent as usize) < n {
                counts[node.parent as usize] += 1;
            }
        }

        let mut offsets = vec![0u32; n];
        let mut total_children = 0u32;
        for i in 0..n {
            offsets[i] = total_children;
            self.nodes[i].set_child_range(total_children, counts[i]);
            total_children += counts[i];
        }

        let mut children_ids = vec![NodeId::NONE; total_children as usize];
        let mut cursors = offsets;
        for (idx, node) in self.nodes.iter().enumerate() {
            if node.parent != NodeId::NONE.0 && (node.parent as usize) < n {
                let p = node.parent as usize;
                let pos = cursors[p] as usize;
                children_ids[pos] = NodeId(idx as u32);
                cursors[p] += 1;
            }
        }

        ScanTree {
            nodes: self.nodes,
            children_ids,
            names: self.names,
            devices: self.devices,
            dir_counts: self.dir_counts,
            errors: self.errors,
        }
    }
}

pub fn join_unix_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        return name.to_string();
    }
    if parent.ends_with('/') {
        format!("{parent}{name}")
    } else {
        format!("{parent}/{name}")
    }
}

pub fn extract_extension(name: &str) -> String {
    if let Some(idx) = name.rfind('.')
        && idx > 0
        && idx < name.len() - 1
    {
        let ext = name[idx..].to_lowercase();
        if ext.len() <= 16 && !ext.contains([' ', '\t']) {
            return ext;
        }
    }
    "[no extension]".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_node_fits_within_56_bytes() {
        assert!(std::mem::size_of::<ArenaNode>() <= 56);
    }

    #[test]
    fn extract_extension_matches_v1_rules() {
        assert_eq!(extract_extension("video.MKV"), ".mkv");
        assert_eq!(extract_extension(".gitignore"), "[no extension]");
        assert_eq!(extract_extension("README"), "[no extension]");
        assert_eq!(extract_extension("archive.tar.gz"), ".gz");
        assert_eq!(
            extract_extension("file.with a very long ext"),
            "[no extension]"
        );
        assert_eq!(
            extract_extension("file.extensiontoolonghere123"),
            "[no extension]"
        );
    }

    #[cfg(unix)]
    #[test]
    fn tree_preserves_non_utf8_name_bytes_and_os_path() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let raw_name = b"bad_\xff_name.bin";
        let mut tree = ScanTree {
            nodes: vec![
                ArenaNode::new(
                    true,
                    10,
                    10,
                    0,
                    0,
                    1,
                    0,
                    0,
                    4,
                    NodeId::NONE,
                    false,
                    false,
                    false,
                    false,
                ),
                ArenaNode::new(
                    false,
                    10,
                    10,
                    0,
                    0,
                    2,
                    0,
                    4,
                    raw_name.len() as u16,
                    NodeId(0),
                    false,
                    false,
                    false,
                    false,
                ),
            ],
            children_ids: vec![NodeId(1)],
            names: [b"root".as_slice(), raw_name.as_slice()].concat(),
            devices: vec![1],
            dir_counts: HashMap::from([(0, DirCounts { files: 1, dirs: 0 })]),
            errors: HashMap::new(),
        };
        tree.nodes[0].set_child_range(0, 1);

        let child = tree.children(tree.root_id())[0];
        assert_eq!(tree.name_bytes(child), raw_name);
        assert_eq!(tree.name_lossy(child), "bad_\u{fffd}_name.bin");
        let built_path = tree.node_os_path(child, Path::new("/tmp/scanroot"));
        assert_eq!(built_path.file_name().unwrap(), OsStr::from_bytes(raw_name));
    }
}
