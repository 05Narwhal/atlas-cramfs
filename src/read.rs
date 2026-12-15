// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! The reader: a mounted image as an `atlas-fs-core` file system.

use std::sync::{Arc, Mutex};

use atlas_fs_core::error::{CorruptKind, Error, Location, Result};
use atlas_fs_core::fs::{
    DirBatch, DirEntry, DirProgress, DirStream, EntryFlags, FileSystem, Metadata, NodeId, NodeKind,
    Owner, Stream, VolumeInfo,
};
use atlas_fs_core::io::block::{BlockSource, check_range};

use crate::format::{
    ByteOrder, Flags, INODE_LEN, Inode, MAGIC, PADDED_AT, PTR_DIRECT, PTR_MASK, PTR_UNCOMPRESSED,
    SUPER_LEN, Super, corrupt, invalid, out_of_range,
};

/// The most nodes [`Cramfs::tree`] walks.
const MAX_TREE_NODES: u32 = 4 << 20;
/// The most bytes of names and link targets [`Cramfs::tree`] holds.
const MAX_TREE_BYTES: u64 = 64 << 20;

/// What `tree` may still spend, and the folders it has walked.
struct TreeBudget {
    nodes: u32,
    bytes: u64,
    folders: std::collections::HashSet<u64>,
}

impl TreeBudget {
    fn spend(&mut self, at: u64, n: u64) -> Result<()> {
        self.bytes = self
            .bytes
            .checked_sub(n)
            .ok_or_else(|| invalid(at, "bytes of names and targets", MAX_TREE_BYTES))?;
        Ok(())
    }
}

/// The longest symbolic link target read.
const MAX_LINK: u64 = 65_535;
/// Block sizes tried when none is given, most common first.
const CANDIDATES: [u32; 8] = [4096, 8192, 16384, 32768, 65536, 2048, 1024, 512];
/// Files examined, and entries walked, when finding the block size.
const PROBE_FILES: usize = 64;
const PROBE_ENTRIES: usize = 4096;

/// How to mount.
#[derive(Debug, Clone, Copy, Default)]
pub struct MountOptions {
    /// The block size of the image (a power of two from 512 to 65536). The
    /// image does not record it: `None` finds it by decompressing the first
    /// blocks of its files.
    pub block_size: Option<u32>,
}

/// A mounted cramfs image.
pub struct Cramfs {
    inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) source: Arc<dyn BlockSource>,
    pub(crate) sup: Super,
    pub(crate) block: u32,
    /// The end of the image: bytes at or past it are not read.
    pub(crate) limit: u64,
}

/// Mounts `source`, finding the block size.
pub fn mount(source: Arc<dyn BlockSource>) -> Result<Cramfs> {
    mount_with(source, MountOptions::default())
}

/// Mounts `source` with `options`.
pub fn mount_with(source: Arc<dyn BlockSource>, options: MountOptions) -> Result<Cramfs> {
    let len = source.len();
    let mut found = None;
    for base in [0, PADDED_AT] {
        let mut head = [0u8; 64];
        if base.saturating_add(SUPER_LEN) > len {
            continue;
        }
        source.read_at(base, &mut head)?;
        let first = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        if first == MAGIC || first.swap_bytes() == MAGIC {
            found = Some(Super::parse(&head, base)?);
            break;
        }
    }
    let Some(sup) = found else {
        let mut head = [0u8; 4];
        if len >= 4 {
            source.read_at(0, &mut head)?;
        }
        return Err(corrupt(
            Location::Byte(0),
            CorruptKind::BadSignature {
                expected: u64::from(MAGIC),
                found: u64::from(u32::from_le_bytes(head)),
            },
        ));
    };
    let min = sup.base.saturating_add(SUPER_LEN).saturating_add(INODE_LEN);
    if sup.size < min {
        return Err(out_of_range(
            sup.base,
            "image size",
            sup.size,
            "root inode end",
            min,
        ));
    }
    if sup.size > len {
        return Err(corrupt(
            Location::Byte(sup.base),
            CorruptKind::Truncated {
                needed: sup.size,
                available: len,
            },
        ));
    }
    let limit = sup.size;
    let mut inner = Inner {
        source,
        sup,
        block: 4096,
        limit,
    };
    inner.block = match options.block_size {
        Some(b) if (512..=65536).contains(&b) && b.is_power_of_two() => b,
        Some(b) => return Err(invalid(0, "block size", u64::from(b))),
        None => inner.detect_block_size(),
    };
    let fs = Cramfs {
        inner: Arc::new(inner),
    };
    let root = fs.inner.inode(fs.inner.root())?;
    if !root.is_dir() {
        return Err(invalid(fs.inner.root(), "root mode", u64::from(root.mode)));
    }
    Ok(fs)
}

impl Inner {
    pub(crate) fn order(&self) -> ByteOrder {
        self.sup.order
    }

    pub(crate) fn root(&self) -> u64 {
        self.sup.base.saturating_add(SUPER_LEN)
    }

    pub(crate) fn read(&self, at: u64, len: usize) -> Result<Vec<u8>> {
        let len64 = u64::try_from(len).unwrap_or(u64::MAX);
        let end = at.saturating_add(len64);
        if end > self.limit {
            return Err(out_of_range(at, "read end", end, "image size", self.limit));
        }
        check_range(at, len, self.source.len())?;
        let mut buf = vec![0u8; len];
        self.source.read_at(at, &mut buf)?;
        Ok(buf)
    }

    pub(crate) fn inode(&self, at: u64) -> Result<Inode> {
        if at < self.root() || !at.is_multiple_of(4) {
            return Err(Error::NotFound { node: at });
        }
        let b = self.read(at, 12)?;
        Ok(Inode::parse(self.order(), &b))
    }

    /// The decoded entries of a folder, one at a time.
    pub(crate) fn walk(&self, node: u64, dir: &Inode) -> Result<Walk> {
        if !dir.is_dir() {
            return Err(Error::NotADirectory { node });
        }
        let size = u64::from(dir.size);
        if size == 0 {
            return Ok(Walk { pos: 0, end: 0 });
        }
        let end = dir.offset.saturating_add(size);
        if dir.offset <= node || dir.offset < self.root() || end > self.limit {
            return Err(out_of_range(
                node,
                "folder entries",
                end,
                "image size",
                self.limit,
            ));
        }
        Ok(Walk {
            pos: dir.offset,
            end,
        })
    }

    pub(crate) fn next(&self, walk: &mut Walk) -> Result<Option<(u64, Inode, String)>> {
        if walk.pos >= walk.end {
            return Ok(None);
        }
        let at = walk.pos;
        let inode = self.inode(at)?;
        let name_len = u64::from(inode.name_len);
        let next = at.saturating_add(INODE_LEN).saturating_add(name_len);
        if name_len == 0 || next > walk.end {
            return Err(invalid(at, "name length", name_len));
        }
        let raw = self.read(
            at.saturating_add(INODE_LEN),
            usize::try_from(name_len).unwrap_or(0),
        )?;
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let name = String::from_utf8_lossy(raw.get(..end).unwrap_or(&[])).into_owned();
        walk.pos = next;
        Ok(Some((at, inode, name)))
    }

    /// The number of blocks of a file of `size` bytes.
    pub(crate) fn blocks_of(&self, size: u64) -> u64 {
        size.div_ceil(u64::from(self.block))
    }

    pub(crate) fn data(self: &Arc<Self>, node: u64, inode: &Inode) -> Result<CramFile> {
        let size = u64::from(inode.size);
        let blocks = self.blocks_of(size);
        let ptrs = inode.offset;
        let first = ptrs.saturating_add(blocks.saturating_mul(4));
        if size > 0 && (ptrs < self.root() || !ptrs.is_multiple_of(4) || first > self.limit) {
            return Err(out_of_range(
                node,
                "block pointers",
                first,
                "image size",
                self.limit,
            ));
        }
        Ok(CramFile {
            inner: Arc::clone(self),
            size,
            ptrs,
            blocks,
            cache: Mutex::new(None),
        })
    }

    /// Picks the block size by decompressing the first blocks of files.
    fn detect_block_size(self: &Inner) -> u32 {
        let me = Arc::new(Inner {
            source: Arc::clone(&self.source),
            sup: self.sup.clone(),
            block: 4096,
            limit: self.limit,
        });
        let files = me.sample_files();
        if files.is_empty() {
            return 4096;
        }
        for &candidate in &CANDIDATES {
            let inner = Arc::new(Inner {
                source: Arc::clone(&me.source),
                sup: me.sup.clone(),
                block: candidate,
                limit: me.limit,
            });
            let good = files.iter().all(|&(node, ref inode)| {
                let Ok(file) = inner.data(node, inode) else {
                    return false;
                };
                let last = file.blocks.saturating_sub(1);
                [0, 1.min(last), last]
                    .iter()
                    .all(|&i| file.block(i).is_ok())
            });
            if good {
                return candidate;
            }
        }
        4096
    }

    /// Up to `PROBE_FILES` files with data, found by walking the tree.
    fn sample_files(self: &Arc<Self>) -> Vec<(u64, Inode)> {
        let mut out = Vec::new();
        let mut stack = vec![self.root()];
        let mut seen = 0usize;
        while let Some(node) = stack.pop() {
            let Ok(dir) = self.inode(node) else { continue };
            let Ok(mut walk) = self.walk(node, &dir) else {
                continue;
            };
            while let Ok(Some((at, inode, _))) = self.next(&mut walk) {
                seen = seen.saturating_add(1);
                if seen > PROBE_ENTRIES || out.len() >= PROBE_FILES {
                    return out;
                }
                if inode.is_dir() {
                    stack.push(at);
                } else if inode.has_blocks() && inode.size > 0 {
                    out.push((at, inode));
                }
            }
        }
        out
    }
}

/// The position in a folder's entries.
pub(crate) struct Walk {
    pos: u64,
    end: u64,
}

/// The data of one file or symbolic link, decompressed block by block.
pub(crate) struct CramFile {
    inner: Arc<Inner>,
    size: u64,
    ptrs: u64,
    blocks: u64,
    cache: Mutex<Option<(u64, Arc<Vec<u8>>)>>,
}

impl CramFile {
    fn pointer(&self, index: u64) -> Result<u32> {
        let at = self.ptrs.saturating_add(index.saturating_mul(4));
        let b = self.inner.read(at, 4)?;
        Ok(self.inner.order().u32(&b))
    }

    /// Where block `index` is stored: its pointer, the image offset of its
    /// pointer, and the span of its stored bytes.
    fn span(&self, index: u64) -> Result<(u32, u64, u64, u64)> {
        let ptr = self.pointer(index)?;
        let at = self.ptrs.saturating_add(index.saturating_mul(4));
        if ptr & PTR_DIRECT != 0 {
            return Err(Error::Unsupported("cramfs direct block pointers".into()));
        }
        let end = u64::from(ptr & PTR_MASK);
        let start = if index == 0 {
            self.ptrs.saturating_add(self.blocks.saturating_mul(4))
        } else {
            u64::from(self.pointer(index.saturating_sub(1))? & PTR_MASK)
        };
        let floor = self.ptrs.saturating_add(self.blocks.saturating_mul(4));
        if end < start || start < floor || end > self.inner.limit {
            return Err(out_of_range(
                at,
                "block end",
                end,
                "image size",
                self.inner.limit,
            ));
        }
        Ok((ptr, at, start, end))
    }

    /// Block `index` as stored: the bytes, and whether they are stored
    /// uncompressed. A hole has no bytes. The bytes are not decompressed, but
    /// their length is checked as `block` checks it.
    fn raw(&self, index: u64) -> Result<RawBlock> {
        if index >= self.blocks {
            return Err(Error::OutOfBounds {
                offset: index,
                len: 1,
                size: self.blocks,
            });
        }
        let bs = u64::from(self.inner.block);
        let want = self.size.saturating_sub(index.saturating_mul(bs)).min(bs);
        let (ptr, at, start, end) = self.span(index)?;
        let clen = end.saturating_sub(start);
        let uncompressed = ptr & PTR_UNCOMPRESSED != 0;
        if clen == 0 {
            return Ok(RawBlock {
                uncompressed: false,
                bytes: Vec::new(),
            });
        }
        if uncompressed && clen != want {
            return Err(invalid(at, "stored block length", clen));
        }
        if !uncompressed && clen > bs.saturating_mul(2).saturating_add(64) {
            return Err(invalid(at, "compressed block length", clen));
        }
        Ok(RawBlock {
            uncompressed,
            bytes: self.inner.read(start, usize::try_from(clen).unwrap_or(0))?,
        })
    }

    /// Block `index`, decompressed.
    pub(crate) fn block(&self, index: u64) -> Result<Arc<Vec<u8>>> {
        if let Ok(guard) = self.cache.lock()
            && let Some((i, data)) = guard.as_ref()
            && *i == index
        {
            return Ok(Arc::clone(data));
        }
        let bs = u64::from(self.inner.block);
        let want = self.size.saturating_sub(index.saturating_mul(bs)).min(bs);
        let (ptr, at, start, end) = self.span(index)?;
        let clen = end.saturating_sub(start);
        let want_len = usize::try_from(want).unwrap_or(0);
        let data = if clen == 0 {
            // A hole.
            vec![0u8; want_len]
        } else if ptr & PTR_UNCOMPRESSED != 0 {
            if clen != want {
                return Err(invalid(at, "stored block length", clen));
            }
            self.inner.read(start, want_len)?
        } else {
            if clen > bs.saturating_mul(2).saturating_add(64) {
                return Err(invalid(at, "compressed block length", clen));
            }
            let raw = self.inner.read(start, usize::try_from(clen).unwrap_or(0))?;
            let out = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&raw, want_len)
                .map_err(|_| {
                    corrupt(
                        Location::Byte(start),
                        CorruptKind::Other("block does not decompress"),
                    )
                })?;
            if out.len() != want_len {
                return Err(invalid(
                    at,
                    "decompressed block length",
                    u64::try_from(out.len()).unwrap_or(0),
                ));
            }
            out
        };
        let data = Arc::new(data);
        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some((index, Arc::clone(&data)));
        }
        Ok(data)
    }
}

impl BlockSource for CramFile {
    fn len(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        512
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_range(offset, buf.len(), self.size)?;
        let bs = u64::from(self.inner.block);
        let mut done = 0usize;
        let mut pos = offset;
        while done < buf.len() {
            let index = pos.checked_div(bs).unwrap_or(0);
            let within = usize::try_from(pos.checked_rem(bs).unwrap_or(0)).unwrap_or(0);
            let block = self.block(index)?;
            let src = block.get(within..).unwrap_or(&[]);
            let n = src.len().min(buf.len().saturating_sub(done));
            if n == 0 {
                return Err(invalid(pos, "block shorter than the file", index));
            }
            let blen = u64::try_from(buf.len()).unwrap_or(u64::MAX);
            buf.get_mut(done..done.saturating_add(n))
                .ok_or(Error::OutOfBounds {
                    offset,
                    len: blen,
                    size: self.size,
                })?
                .copy_from_slice(src.get(..n).unwrap_or(&[]));
            done = done.saturating_add(n);
            pos = pos.saturating_add(u64::try_from(n).unwrap_or(0));
        }
        Ok(())
    }
}

/// One block of a file as the image stores it.
#[derive(Debug, Clone)]
pub struct RawBlock {
    /// Stored as it is, not deflated.
    pub uncompressed: bool,
    /// The stored bytes; empty for a hole.
    pub bytes: Vec<u8>,
}

/// A file's data with access to its stored blocks, so [`crate::build`] can
/// copy them into a new image without inflating and deflating them again.
/// Reading it as a [`BlockSource`] gives the decompressed bytes.
pub struct RawFile {
    file: CramFile,
}

impl RawFile {
    /// The block size of the image this file is in.
    pub fn block_size(&self) -> u32 {
        self.file.inner.block
    }

    /// The number of blocks.
    pub fn block_count(&self) -> u64 {
        self.file.blocks
    }

    /// Block `index` as stored.
    pub fn raw_block(&self, index: u64) -> Result<RawBlock> {
        self.file.raw(index)
    }
}

impl BlockSource for RawFile {
    fn len(&self) -> u64 {
        self.file.len()
    }

    fn sector_size(&self) -> u32 {
        512
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.file.read_at(offset, buf)
    }
}

impl Cramfs {
    /// The whole tree, ready to encode again. File data stays in the image
    /// (nothing is read until [`crate::build::encode`] runs) and is copied
    /// block by block as stored.
    pub fn tree(&self) -> Result<crate::build::Node> {
        let mut budget = TreeBudget {
            nodes: MAX_TREE_NODES,
            bytes: MAX_TREE_BYTES,
            folders: std::collections::HashSet::new(),
        };
        self.node_tree(self.inner.root(), "", 0, &mut budget)
    }

    fn node_tree(
        &self,
        at: u64,
        name: &str,
        depth: u32,
        budget: &mut TreeBudget,
    ) -> Result<crate::build::Node> {
        use crate::build::{Content, Data, Node};
        if depth > 256 {
            return Err(invalid(at, "folder depth", u64::from(depth)));
        }
        // A folder that lists itself would otherwise be walked without end.
        budget.nodes = budget
            .nodes
            .checked_sub(1)
            .ok_or_else(|| invalid(at, "entries in the image", u64::from(MAX_TREE_NODES)))?;
        budget.spend(at, name.len() as u64)?;
        let inode = self.inner.inode(at)?;
        let content = if inode.is_dir() {
            // A folder has one name: its entries reached twice are a cycle or a shared subtree.
            if inode.size > 0 && !budget.folders.insert(inode.offset) {
                return Err(invalid(at, "folder listed twice", inode.offset));
            }
            let mut kids = Vec::new();
            let mut walk = self.inner.walk(at, &inode)?;
            while let Some((child_at, _, child)) = self.inner.next(&mut walk)? {
                if kids.len() >= 1 << 20 {
                    return Err(invalid(at, "entries in a folder", 1 << 20));
                }
                kids.push(self.node_tree(child_at, &child, depth.saturating_add(1), budget)?);
            }
            Content::Dir(kids)
        } else if inode.is_file() {
            Content::File(Data::Raw(Arc::new(RawFile {
                file: self.inner.data(at, &inode)?,
            })))
        } else if inode.is_link() {
            budget.spend(at, u64::from(inode.size))?;
            Content::Link(self.link_target(at, &inode)?)
        } else {
            Content::Special { rdev: inode.size }
        };
        Ok(Node {
            name: name.into(),
            mode: inode.mode,
            uid: u32::from(inode.uid),
            gid: u32::from(inode.gid),
            content,
        })
    }

    /// The block size in use.
    pub fn block_size(&self) -> u32 {
        self.inner.block
    }

    /// The byte order of the image.
    pub fn byte_order(&self) -> ByteOrder {
        self.inner.order()
    }

    /// The superblock's feature flags.
    pub fn flags(&self) -> Flags {
        self.inner.sup.flags
    }

    /// Where the superblock starts: 0, or 512 for a padded image.
    pub fn base(&self) -> u64 {
        self.inner.sup.base
    }

    /// The volume name from the superblock.
    pub fn name(&self) -> &str {
        &self.inner.sup.name
    }

    /// The image's own CRC, the edition, the block count and the file count
    /// as the superblock records them.
    pub fn fsid(&self) -> (u32, u32, u32, u32) {
        let s = &self.inner.sup;
        (s.crc, s.edition, s.blocks, s.files)
    }

    /// Checks the superblock's CRC-32 over the image from the superblock on
    /// (with the CRC field read as zero), as `fsck.cramfs` does.
    pub fn verify_crc(&self) -> Result<bool> {
        let inner = &self.inner;
        let mut crc = 0u32;
        let mut at = inner.sup.base;
        let mut buf = vec![0u8; 1 << 20];
        let crc_at = inner.sup.base.saturating_add(32);
        while at < inner.limit {
            let n =
                usize::try_from(inner.limit.saturating_sub(at).min(buf.len() as u64)).unwrap_or(0);
            let chunk = buf.get_mut(..n).ok_or(Error::InvalidCursor)?;
            inner.source.read_bulk(at, chunk)?;
            for k in 0..4u64 {
                let p = crc_at.saturating_add(k);
                if p >= at
                    && let Some(b) =
                        chunk.get_mut(usize::try_from(p.saturating_sub(at)).unwrap_or(usize::MAX))
                {
                    *b = 0;
                }
            }
            crc = crate::format::crc32(crc, chunk);
            at = at.saturating_add(n as u64);
        }
        Ok(crc == inner.sup.crc)
    }

    fn node_entry(&self, at: u64, inode: &Inode) -> NodeKind {
        let _ = at;
        if inode.is_dir() {
            NodeKind::Directory
        } else if inode.is_file() {
            NodeKind::File
        } else if inode.is_link() {
            NodeKind::Symlink
        } else {
            NodeKind::Other
        }
    }

    fn link_target(&self, node: u64, inode: &Inode) -> Result<String> {
        let size = u64::from(inode.size);
        if size > MAX_LINK {
            return Err(out_of_range(
                node,
                "link length",
                size,
                "link limit",
                MAX_LINK,
            ));
        }
        let file = self.inner.data(node, inode)?;
        let mut buf = vec![0u8; usize::try_from(size).unwrap_or(0)];
        file.read_at(0, &mut buf)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }
}

struct CramDir {
    inner: Arc<Inner>,
    walk: Walk,
    done: bool,
}

impl DirStream for CramDir {
    fn next_batch(&mut self, out: &mut DirBatch, max: usize) -> Result<DirProgress> {
        if self.done {
            return Ok(DirProgress::Done);
        }
        let mut added = 0usize;
        while added < max {
            match self.inner.next(&mut self.walk) {
                Ok(Some((at, inode, name))) => {
                    if name == "." || name == ".." {
                        continue;
                    }
                    let kind = if inode.is_dir() {
                        NodeKind::Directory
                    } else if inode.is_file() {
                        NodeKind::File
                    } else if inode.is_link() {
                        NodeKind::Symlink
                    } else {
                        NodeKind::Other
                    };
                    out.push(DirEntry {
                        node: NodeId(at),
                        name: &name,
                        kind,
                        size: matches!(kind, NodeKind::File | NodeKind::Symlink)
                            .then_some(u64::from(inode.size)),
                        resource_size: None,
                        modified: None,
                        flags: EntryFlags::EMPTY,
                    });
                    added = added.saturating_add(1);
                }
                Ok(None) => {
                    self.done = true;
                    return Ok(DirProgress::Done);
                }
                Err(e) => {
                    self.done = true;
                    return Err(e);
                }
            }
        }
        Ok(DirProgress::More)
    }
}

impl FileSystem for Cramfs {
    fn capabilities(&self) -> Option<&'static atlas_fs_core::capability::Capabilities> {
        crate::CAPABILITIES.first()
    }

    fn info(&self) -> VolumeInfo {
        let mut info = VolumeInfo::new(if self.inner.sup.name.is_empty() {
            "cramfs"
        } else {
            self.inner.sup.name.as_str()
        });
        info.format = Some("cramfs");
        info.total_bytes = Some(self.inner.limit);
        info
    }

    fn root(&self) -> NodeId {
        NodeId(self.inner.root())
    }

    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        let inode = self.inner.inode(node.0)?;
        let kind = self.node_entry(node.0, &inode);
        let link_target = if kind == NodeKind::Symlink {
            Some(self.link_target(node.0, &inode)?)
        } else {
            None
        };
        Ok(Metadata {
            node,
            kind,
            size: (kind != NodeKind::Directory).then_some(u64::from(inode.size)),
            resource_size: None,
            created: None,
            modified: None,
            accessed: None,
            flags: EntryFlags::EMPTY,
            link_target,
            finder_codes: None,
            owner: Some(Owner {
                user: u32::from(inode.uid),
                group: u32::from(inode.gid),
                mode: inode.mode,
            }),
            attributes: None,
            finder_info: None,
        })
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<Option<NodeId>> {
        let inode = self.inner.inode(dir.0)?;
        let mut walk = self.inner.walk(dir.0, &inode)?;
        while let Some((at, _, found)) = self.inner.next(&mut walk)? {
            if found == name {
                return Ok(Some(NodeId(at)));
            }
        }
        Ok(None)
    }

    fn read_dir(&self, dir: NodeId) -> Result<Box<dyn DirStream>> {
        let inode = self.inner.inode(dir.0)?;
        let walk = self.inner.walk(dir.0, &inode)?;
        Ok(Box::new(CramDir {
            inner: Arc::clone(&self.inner),
            walk,
            done: false,
        }))
    }

    fn open(&self, node: NodeId, stream: Stream) -> Result<Arc<dyn BlockSource>> {
        let inode = self.inner.inode(node.0)?;
        if inode.is_dir() {
            return Err(Error::IsADirectory { node: node.0 });
        }
        if stream == Stream::Resource {
            return Err(Error::NoSuchStream { node: node.0 });
        }
        if !inode.has_blocks() {
            return Err(Error::NoSuchStream { node: node.0 });
        }
        Ok(Arc::new(self.inner.data(node.0, &inode)?))
    }
}
