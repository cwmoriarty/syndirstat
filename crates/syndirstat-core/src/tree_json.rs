use std::fmt;
use std::io::{self, BufReader, BufWriter, Read, Write};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};

use crate::models::ScanSnapshot;
use crate::tree::{ArenaNode, DirCounts, NodeId, ScanTree, ScanTreeBuilder, extract_extension};

pub const MAX_CHILDREN_PER_DIR: usize = 2000;

pub fn write_snapshot_json(
    w: impl Write,
    snap: &ScanSnapshot,
    max_children: usize,
    include_paths: bool,
) -> io::Result<()> {
    let head = serde_json::to_vec(snap).map_err(io::Error::other)?;
    let mut bw = BufWriter::with_capacity(64 * 1024, w);

    if snap.tree.is_empty() {
        bw.write_all(&head)?;
        bw.write_all(b"\n")?;
        return bw.flush();
    }

    if head.len() >= 2 && head.ends_with(b"}") {
        bw.write_all(&head[..head.len() - 1])?;
        if head.len() > 2 {
            bw.write_all(b",")?;
        }
    } else {
        bw.write_all(b"{")?;
    }
    bw.write_all(b"\"root\":")?;

    stream_tree_json(
        &mut bw,
        &snap.tree,
        &snap.root_path,
        max_children,
        include_paths,
        false,
    )?;
    bw.write_all(b"}\n")?;
    bw.flush()
}

pub fn write_tree_gzip(w: impl Write, tree: &ScanTree) -> io::Result<()> {
    let bw = BufWriter::with_capacity(64 * 1024, w);
    let mut gz = GzEncoder::new(bw, Compression::fast());
    if tree.is_empty() {
        gz.write_all(b"null")?;
    } else {
        stream_tree_json(&mut gz, tree, "", 0, false, true)?;
    }
    let mut bw = gz.finish()?;
    bw.flush()
}

pub fn read_tree_gzip(r: impl Read) -> io::Result<ScanTree> {
    let br = BufReader::with_capacity(64 * 1024, r);
    let gz = GzDecoder::new(br);
    let mut de = serde_json::Deserializer::from_reader(BufReader::with_capacity(64 * 1024, gz));
    de.disable_recursion_limit();

    let mut builder = ScanTreeBuilder::default();
    NodeSeed {
        builder: &mut builder,
        parent: NodeId::NONE,
        depth: 0,
    }
    .deserialize(&mut de)
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    Ok(builder.finish())
}

fn stream_tree_json(
    w: &mut impl Write,
    tree: &ScanTree,
    root_path: &str,
    max_children: usize,
    include_paths: bool,
    include_extended_meta: bool,
) -> io::Result<()> {
    enum Step {
        Open {
            id: NodeId,
            is_root: bool,
        },
        Comma,
        Aggregate {
            count: usize,
            size: u64,
            allocated: u64,
            files: u64,
        },
        CloseDir {
            pop_path: bool,
        },
    }

    let mut path_buf = if include_paths {
        root_path.to_string()
    } else {
        String::new()
    };
    let mut path_lens: Vec<usize> = Vec::new();
    let mut stack = vec![Step::Open {
        id: tree.root_id(),
        is_root: true,
    }];

    while let Some(step) = stack.pop() {
        match step {
            Step::Comma => {
                w.write_all(b",")?;
            }
            Step::Aggregate {
                count,
                size,
                allocated,
                files,
            } => {
                w.write_all(b"{\"name\":")?;
                let label = format!("{count} smaller items");
                write_json_str(w, &label)?;
                w.write_all(b",\"is_dir\":false,\"size\":")?;
                write_u64(w, size)?;
                w.write_all(b",\"allocated\":")?;
                write_u64(w, allocated)?;
                w.write_all(b",\"mtime\":0,\"ext\":\"[aggregate]\",\"files\":")?;
                write_u64(w, files)?;
                w.write_all(b",\"is_aggregate\":true}")?;
            }
            Step::CloseDir { pop_path } => {
                w.write_all(b"]}")?;
                if pop_path && let Some(prev) = path_lens.pop() {
                    path_buf.truncate(prev);
                }
            }
            Step::Open { id, is_root } => {
                let node = tree.node(id);
                let name = tree.name_lossy(id);

                let pop_path = if include_paths && !is_root {
                    let prev = path_buf.len();
                    path_lens.push(prev);
                    if !path_buf.is_empty() && !path_buf.ends_with('/') {
                        path_buf.push('/');
                    }
                    path_buf.push_str(&name);
                    true
                } else {
                    false
                };

                w.write_all(b"{\"name\":")?;
                write_json_str(w, &name)?;

                if include_paths {
                    w.write_all(b",\"path\":")?;
                    write_json_str(w, &path_buf)?;
                }

                if node.is_dir() {
                    w.write_all(b",\"is_dir\":true")?;
                } else {
                    w.write_all(b",\"is_dir\":false")?;
                }

                w.write_all(b",\"size\":")?;
                write_u64(w, node.size)?;
                w.write_all(b",\"allocated\":")?;
                write_u64(w, node.allocated)?;
                w.write_all(b",\"mtime\":")?;
                write_i64(w, node.mtime)?;

                if !node.is_dir() {
                    let ext = extract_extension(&name);
                    w.write_all(b",\"ext\":")?;
                    write_json_str(w, &ext)?;
                }

                let counts = tree.dir_counts(id);
                if counts.files != 0 {
                    w.write_all(b",\"files\":")?;
                    write_u64(w, counts.files)?;
                }
                if counts.dirs != 0 {
                    w.write_all(b",\"dirs\":")?;
                    write_u64(w, counts.dirs)?;
                }
                if node.is_recycle() {
                    w.write_all(b",\"is_recycle\":true")?;
                }
                if node.is_syno_meta() {
                    w.write_all(b",\"is_syno_meta\":true")?;
                }
                if let Some(err) = tree.node_error(id) {
                    w.write_all(b",\"error\":")?;
                    write_json_str(w, err)?;
                }

                if include_extended_meta {
                    if node.mtime_nsec != 0 {
                        w.write_all(b",\"mtime_nsec\":")?;
                        write_u64(w, u64::from(node.mtime_nsec))?;
                    }
                    if node.ino != 0 {
                        w.write_all(b",\"ino\":")?;
                        write_u64(w, node.ino)?;
                    }
                    if let Some(dev) = tree.dev(id) {
                        w.write_all(b",\"dev\":")?;
                        write_u64(w, dev)?;
                    }
                    if node.has_skipped_children() {
                        w.write_all(b",\"has_skipped_children\":true")?;
                    }
                }

                let children = tree.children(id);
                if children.is_empty() {
                    w.write_all(b"}")?;
                    if pop_path && let Some(prev) = path_lens.pop() {
                        path_buf.truncate(prev);
                    }
                } else {
                    w.write_all(b",\"children\":[")?;
                    let limit = if max_children > 0 && children.len() > max_children {
                        max_children
                    } else {
                        children.len()
                    };

                    stack.push(Step::CloseDir { pop_path });

                    if limit < children.len() {
                        let rest = &children[limit..];
                        let mut agg_size = 0u64;
                        let mut agg_alloc = 0u64;
                        let mut agg_files = 0u64;
                        for &cid in rest {
                            let c = tree.node(cid);
                            agg_size = agg_size.saturating_add(c.size);
                            agg_alloc = agg_alloc.saturating_add(c.allocated);
                            if c.is_dir() {
                                agg_files = agg_files.saturating_add(tree.dir_counts(cid).files);
                            } else {
                                agg_files = agg_files.saturating_add(1);
                            }
                        }
                        stack.push(Step::Aggregate {
                            count: rest.len(),
                            size: agg_size,
                            allocated: agg_alloc,
                            files: agg_files,
                        });
                        if limit > 0 {
                            stack.push(Step::Comma);
                        }
                    }

                    for i in (0..limit).rev() {
                        if i + 1 < limit {
                            stack.push(Step::Comma);
                        }
                        stack.push(Step::Open {
                            id: children[i],
                            is_root: false,
                        });
                    }
                }
            }
        }
    }

    Ok(())
}

fn write_u64(w: &mut impl Write, v: u64) -> io::Result<()> {
    write!(w, "{v}")
}

fn write_i64(w: &mut impl Write, v: i64) -> io::Result<()> {
    write!(w, "{v}")
}

fn write_json_str(w: &mut impl Write, s: &str) -> io::Result<()> {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    w.write_all(b"\"")?;
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            if b >= 0x20 && b != b'"' && b != b'\\' {
                i += 1;
                continue;
            }
            w.write_all(&bytes[start..i])?;
            match b {
                b'"' => w.write_all(b"\\\"")?,
                b'\\' => w.write_all(b"\\\\")?,
                b'\n' => w.write_all(b"\\n")?,
                b'\r' => w.write_all(b"\\r")?,
                b'\t' => w.write_all(b"\\t")?,
                _ => {
                    let esc = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX[(b >> 4) as usize],
                        HEX[(b & 0x0f) as usize],
                    ];
                    w.write_all(&esc)?;
                }
            }
            i += 1;
            start = i;
            continue;
        }

        // Escape U+2028 (E2 80 A8) and U+2029 (E2 80 A9) for JS embedding safety.
        if b == 0xE2 && i + 2 < bytes.len() && bytes[i + 1] == 0x80 {
            if bytes[i + 2] == 0xA8 {
                w.write_all(&bytes[start..i])?;
                w.write_all(b"\\u2028")?;
                i += 3;
                start = i;
                continue;
            }
            if bytes[i + 2] == 0xA9 {
                w.write_all(&bytes[start..i])?;
                w.write_all(b"\\u2029")?;
                i += 3;
                start = i;
                continue;
            }
        }
        i += 1;
    }

    w.write_all(&bytes[start..])?;
    w.write_all(b"\"")
}

const MAX_TREE_JSON_DEPTH: usize = 1024;

struct NodeSeed<'a> {
    builder: &'a mut ScanTreeBuilder,
    parent: NodeId,
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for NodeSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if self.depth > MAX_TREE_JSON_DEPTH {
            return Err(de::Error::custom("tree JSON exceeds maximum nesting depth"));
        }
        deserializer.deserialize_any(NodeVisitor {
            builder: self.builder,
            parent: self.parent,
            depth: self.depth,
        })
    }
}

struct NodeVisitor<'a> {
    builder: &'a mut ScanTreeBuilder,
    parent: NodeId,
    depth: usize,
}

impl<'de> Visitor<'de> for NodeVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a FileNode JSON object or null")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let my_id = self.builder.push_placeholder(self.parent);
        let mut name = String::new();
        let mut is_dir = false;
        let mut size = 0u64;
        let mut allocated = 0u64;
        let mut mtime = 0i64;
        let mut mtime_nsec = 0u32;
        let mut ino = 0u64;
        let mut dev: Option<u64> = None;
        let mut files = 0u64;
        let mut dirs = 0u64;
        let mut is_recycle = false;
        let mut is_syno_meta = false;
        let mut has_skipped_children = false;
        let mut error = String::new();

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "name" => name = map.next_value()?,
                "is_dir" => is_dir = map.next_value()?,
                "size" => size = map.next_value::<i64>()?.max(0) as u64,
                "allocated" => allocated = map.next_value::<i64>()?.max(0) as u64,
                "mtime" => mtime = map.next_value()?,
                "mtime_nsec" => mtime_nsec = map.next_value()?,
                "ino" => ino = map.next_value()?,
                "dev" => dev = Some(map.next_value()?),
                "files" => files = map.next_value::<i64>()?.max(0) as u64,
                "dirs" => dirs = map.next_value::<i64>()?.max(0) as u64,
                "is_recycle" => is_recycle = map.next_value()?,
                "is_syno_meta" => is_syno_meta = map.next_value()?,
                "has_skipped_children" => has_skipped_children = map.next_value()?,
                "error" => error = map.next_value()?,
                "children" => {
                    map.next_value_seed(ChildrenSeed {
                        builder: self.builder,
                        parent: my_id,
                        depth: self.depth + 1,
                    })?;
                }
                _ => {
                    let _ = map.next_value::<de::IgnoredAny>()?;
                }
            }
        }

        let (name_off, name_len) = self.builder.push_name(name.as_bytes());
        let dev_idx = self.builder.intern_device(dev);
        let has_error = !error.is_empty();
        self.builder.nodes[my_id.0 as usize] = ArenaNode::new(
            is_dir,
            size,
            allocated,
            mtime,
            mtime_nsec,
            ino,
            dev_idx,
            name_off,
            name_len,
            self.parent,
            is_recycle,
            is_syno_meta,
            has_skipped_children,
            has_error,
        );
        if is_dir && (files != 0 || dirs != 0) {
            self.builder
                .dir_counts
                .insert(my_id.0, DirCounts { files, dirs });
        }
        if has_error {
            self.builder.errors.insert(my_id.0, error);
        }

        Ok(())
    }
}

struct ChildrenSeed<'a> {
    builder: &'a mut ScanTreeBuilder,
    parent: NodeId,
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for ChildrenSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_seq(ChildrenVisitor {
            builder: self.builder,
            parent: self.parent,
            depth: self.depth,
        })
    }
}

struct ChildrenVisitor<'a> {
    builder: &'a mut ScanTreeBuilder,
    parent: NodeId,
    depth: usize,
}

impl<'de> Visitor<'de> for ChildrenVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of child FileNode objects")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq
            .next_element_seed(NodeSeed {
                builder: self.builder,
                parent: self.parent,
                depth: self.depth,
            })?
            .is_some()
        {}
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{BloatReport, ScanSnapshot};
    use crate::tree::{ArenaNode, DirCounts, NodeId, ScanTree};
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn write_snapshot_json_escapes_and_folds_aggregate_tail() {
        let mut nodes = vec![ArenaNode::new(
            true,
            0,
            0,
            100,
            0,
            1,
            0,
            0,
            3,
            NodeId::NONE,
            false,
            false,
            false,
            false,
        )];
        let mut names = b"big".to_vec();
        let mut children_ids = Vec::new();
        let mut total_size = 0u64;
        for i in 0..10u64 {
            let name = format!("f{i}.bin");
            let off = names.len() as u32;
            names.extend_from_slice(name.as_bytes());
            let sz = 100 - i;
            total_size += sz;
            let nid = NodeId(nodes.len() as u32);
            nodes.push(ArenaNode::new(
                false,
                sz,
                sz,
                50,
                0,
                10 + i,
                0,
                off,
                name.len() as u16,
                NodeId(0),
                false,
                false,
                false,
                false,
            ));
            children_ids.push(nid);
        }
        nodes[0].size = total_size;
        nodes[0].allocated = total_size;
        nodes[0].set_child_range(0, 10);

        let tree = ScanTree {
            nodes,
            children_ids,
            names,
            devices: vec![1],
            dir_counts: HashMap::from([(0, DirCounts { files: 10, dirs: 0 })]),
            errors: HashMap::new(),
        };

        let snap = ScanSnapshot {
            id: "snap-1".to_string(),
            created_at: "2026-12-03T18:00:00Z".to_string(),
            volume_path: "/volume1".to_string(),
            root_path: "/volume1/big".to_string(),
            total_bytes: total_size,
            total_allocated: total_size,
            total_files: 10,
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
        };

        let mut buf = Vec::new();
        write_snapshot_json(&mut buf, &snap, 4, false).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(v["id"], "snap-1");
        assert!(v.get("bloat_report").is_some());
        let kids = v["root"]["children"].as_array().unwrap();
        assert_eq!(kids.len(), 5);
        assert!(kids[0].get("path").is_none());
        let agg = &kids[4];
        assert_eq!(agg["is_aggregate"], true);
        assert_eq!(agg["ext"], "[aggregate]");
        assert_eq!(agg["files"], 6);
        assert_eq!(agg["size"], 561);
    }

    #[test]
    fn write_snapshot_json_escapes_special_characters_and_includes_paths() {
        let tricky = [
            "quote\"name",
            "back\\slash",
            "new\nline",
            "tab\tname",
            "ctl\x01x",
            "日本語.mkv",
            "sep\u{2028}x",
        ];
        let mut builder = ScanTreeBuilder::default();
        let (r_off, r_len) = builder.push_name(b"share");
        builder.nodes.push(ArenaNode::new(
            true,
            tricky.len() as u64,
            tricky.len() as u64,
            0,
            0,
            1,
            0,
            r_off,
            r_len,
            NodeId::NONE,
            false,
            false,
            false,
            false,
        ));
        for (idx, name) in tricky.iter().enumerate() {
            let (off, len) = builder.push_name(name.as_bytes());
            builder.nodes.push(ArenaNode::new(
                false,
                1,
                1,
                0,
                0,
                (idx + 2) as u64,
                0,
                off,
                len,
                NodeId(0),
                false,
                false,
                false,
                false,
            ));
        }
        builder.dir_counts.insert(
            0,
            DirCounts {
                files: tricky.len() as u64,
                dirs: 0,
            },
        );
        let tree = builder.finish();
        let snap = ScanSnapshot {
            id: "esc".to_string(),
            created_at: "2026-12-03T18:00:00Z".to_string(),
            volume_path: "/volume1".to_string(),
            root_path: "/volume1/share".to_string(),
            total_bytes: tricky.len() as u64,
            total_allocated: tricky.len() as u64,
            total_files: tricky.len() as u64,
            total_dirs: 0,
            duration_secs: 0.01,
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
        };

        let mut buf = Vec::new();
        write_snapshot_json(&mut buf, &snap, 0, true).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(v["root"]["path"], "/volume1/share");
        let kids = v["root"]["children"].as_array().unwrap();
        assert_eq!(kids.len(), tricky.len());
        for (i, want) in tricky.iter().enumerate() {
            assert_eq!(kids[i]["name"], *want);
            assert_eq!(kids[i]["path"], format!("/volume1/share/{want}"));
        }
    }

    #[test]
    fn tree_gzip_round_trips_and_decodes_v1_json() {
        let legacy_json = br#"{"name":"share","is_dir":true,"size":1024,"allocated":4096,"mtime":1700000000,"files":1,"dirs":1,"children":[{"name":"sub","is_dir":true,"size":1024,"allocated":4096,"mtime":1700000000,"files":1,"is_recycle":true,"children":[{"name":"old.mkv","is_dir":false,"size":1024,"allocated":4096,"mtime":1700000000,"ext":".mkv"}]}]}"#;
        let mut gz = Vec::new();
        {
            let mut enc = GzEncoder::new(&mut gz, Compression::fast());
            enc.write_all(legacy_json).unwrap();
            enc.finish().unwrap();
        }

        let hydrated = read_tree_gzip(gz.as_slice()).unwrap();
        assert_eq!(hydrated.node(hydrated.root_id()).size, 1024);
        let sub_id = hydrated.children(hydrated.root_id())[0];
        assert!(hydrated.node(sub_id).is_recycle());
        let file_id = hydrated.children(sub_id)[0];
        assert_eq!(hydrated.name_lossy(file_id), "old.mkv");

        let mut reencoded = Vec::new();
        write_tree_gzip(&mut reencoded, &hydrated).unwrap();
        let round2 = read_tree_gzip(reencoded.as_slice()).unwrap();
        assert_eq!(round2.len(), hydrated.len());
        assert_eq!(round2.node(round2.root_id()).size, 1024);
    }

    #[test]
    fn tree_gzip_preserves_extended_metadata_fields() {
        let mut builder = ScanTreeBuilder::default();
        let dev_idx = builder.intern_device(Some(42));
        let (r_off, r_len) = builder.push_name(b"root");
        builder.nodes.push(ArenaNode::new(
            true,
            2048,
            4096,
            1_700_000_000,
            123_456_789,
            10,
            dev_idx,
            r_off,
            r_len,
            NodeId::NONE,
            false,
            false,
            true,
            false,
        ));
        let (f_off, f_len) = builder.push_name(b"data.bin");
        builder.nodes.push(ArenaNode::new(
            false,
            2048,
            4096,
            1_700_000_001,
            987_654_321,
            99,
            dev_idx,
            f_off,
            f_len,
            NodeId(0),
            false,
            false,
            false,
            false,
        ));
        builder
            .dir_counts
            .insert(0, DirCounts { files: 1, dirs: 0 });
        let tree = builder.finish();

        let mut gz = Vec::new();
        write_tree_gzip(&mut gz, &tree).unwrap();
        let decoded = read_tree_gzip(gz.as_slice()).unwrap();

        let r = decoded.node(decoded.root_id());
        assert!(r.has_skipped_children());
        assert_eq!(r.mtime_nsec, 123_456_789);
        assert_eq!(decoded.dev(decoded.root_id()), Some(42));

        let f_id = decoded.children(decoded.root_id())[0];
        let f = decoded.node(f_id);
        assert_eq!(f.ino, 99);
        assert_eq!(f.mtime_nsec, 987_654_321);
        assert_eq!(decoded.dev(f_id), Some(42));
    }

    #[test]
    fn tree_gzip_handles_empty_tree_round_trip() {
        let empty = ScanTree::default();
        let mut gz = Vec::new();
        write_tree_gzip(&mut gz, &empty).unwrap();
        let decoded = read_tree_gzip(gz.as_slice()).unwrap();
        assert!(decoded.is_empty());
    }
}
