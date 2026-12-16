// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Encodes a tree as a cramfs image.
//!
//! The layout is `mkfs.cramfs`'s kind: the superblock, the root inode, one
//! contiguous run of inodes and names for every folder (the root's first, then
//! the others depth first, each after the inode that points at it), then the
//! data of every file and link, each as an array of block end offsets followed
//! by zlib-compressed blocks. File data streams from a [`BlockSource`] one
//! block at a time.

use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::io::block::BlockSource;

use crate::format::{
    ByteOrder, Flags, INODE_LEN, Inode, MAGIC, MAX_FILE_SIZE, MAX_IMAGE_SIZE, MAX_NAME_LEN,
    PADDED_AT, PTR_MASK, PTR_UNCOMPRESSED, SIGNATURE, SUPER_LEN, crc32,
};
use crate::read::RawFile;

/// What a file's bytes are.
#[derive(Clone)]
pub enum Data {
    /// Bytes in memory.
    Bytes(Arc<[u8]>),
    /// Bytes read from a source when the image is encoded.
    Source(Arc<dyn BlockSource>),
    /// A file of a mounted cramfs image ([`crate::Cramfs::tree`]). Its stored
    /// blocks are copied as they are when the block size is the same.
    Raw(Arc<RawFile>),
}

impl Data {
    fn len(&self) -> u64 {
        match self {
            Self::Bytes(b) => u64::try_from(b.len()).unwrap_or(u64::MAX),
            Self::Source(s) => s.len(),
            Self::Raw(r) => r.len(),
        }
    }

    fn read(&self, at: u64, buf: &mut [u8]) -> Result<()> {
        match self {
            Self::Bytes(b) => {
                let start = usize::try_from(at).unwrap_or(usize::MAX);
                let part =
                    b.get(start..start.saturating_add(buf.len()))
                        .ok_or(Error::OutOfBounds {
                            offset: at,
                            len: buf.len() as u64,
                            size: self.len(),
                        })?;
                buf.copy_from_slice(part);
                Ok(())
            }
            Self::Source(s) => s.read_at(at, buf),
            Self::Raw(r) => r.read_at(at, buf),
        }
    }
}

/// What a node is.
#[derive(Clone)]
pub enum Content {
    /// A regular file.
    File(Data),
    /// A folder: its children, in any order (they are sorted by name).
    Dir(Vec<Node>),
    /// A symbolic link and its target.
    Link(String),
    /// A device, pipe or socket: the node's `mode` carries the type bits
    /// (`0o20000` character device, `0o60000` block device, `0o10000` pipe,
    /// `0o140000` socket); `rdev` is stored where a file's size would be.
    Special {
        /// The device number.
        rdev: u32,
    },
}

/// A named node and its owner and mode.
#[derive(Clone)]
pub struct Node {
    /// The name (empty for the root).
    pub name: String,
    /// The permission bits (`0o7777`); the type bits come from the content.
    pub mode: u16,
    /// The owning user, 16 bits.
    pub uid: u32,
    /// The owning group, 8 bits: cramfs keeps no more.
    pub gid: u32,
    /// What it is.
    pub content: Content,
}

impl Node {
    /// A folder named `name`.
    pub fn dir(name: &str, mode: u16, children: Vec<Node>) -> Self {
        Self {
            name: name.into(),
            mode,
            uid: 0,
            gid: 0,
            content: Content::Dir(children),
        }
    }

    /// A file named `name`.
    pub fn file(name: &str, mode: u16, data: Data) -> Self {
        Self {
            name: name.into(),
            mode,
            uid: 0,
            gid: 0,
            content: Content::File(data),
        }
    }

    /// A symbolic link named `name`.
    pub fn link(name: &str, target: &str) -> Self {
        Self {
            name: name.into(),
            mode: 0o777,
            uid: 0,
            gid: 0,
            content: Content::Link(target.into()),
        }
    }

    fn type_bits(&self) -> u16 {
        match self.content {
            Content::Dir(_) => 0x4000,
            Content::File(_) => 0x8000,
            Content::Link(_) => 0xa000,
            Content::Special { .. } => self.mode & 0xf000,
        }
    }
}

/// How to encode.
#[derive(Debug, Clone)]
pub struct Options {
    /// Byte order of the image.
    pub order: ByteOrder,
    /// Block size, a power of two from 512 to 65536. Linux mounts only its page size.
    pub block_size: u32,
    /// Store blocks of zeros as zero-length blocks (sets the holes flag).
    pub holes: bool,
    /// Start the image with 512 bytes of padding and the superblock after it.
    pub padded: bool,
    /// The volume name, at most 15 bytes.
    pub name: String,
    /// The edition number.
    pub edition: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            order: ByteOrder::Little,
            block_size: 4096,
            holes: false,
            padded: false,
            name: "Compressed".into(),
            edition: 0,
        }
    }
}

struct Flat<'a> {
    node: &'a Node,
    /// Sorted children, as indexes into the arena.
    kids: Vec<usize>,
    group: u64,
    offset: u64,
    size: u32,
}

fn refuse(text: &'static str) -> Error {
    Error::Unsupported(text.into())
}

fn name_len(name: &str) -> Result<u32> {
    let n = name.len();
    if n == 0 || n > MAX_NAME_LEN || name.contains(['/', '\0']) || name == "." || name == ".." {
        return Err(Error::InvalidName {
            reason: "not a cramfs name (1 to 252 bytes, no slash)".into(),
        });
    }
    let units = n.div_ceil(4);
    Ok(u32::try_from(units.saturating_mul(4)).unwrap_or(0))
}

/// The size an entry takes in its folder: the inode and the padded name.
fn entry_len(name: &str) -> Result<u64> {
    Ok(INODE_LEN.saturating_add(u64::from(name_len(name)?)))
}

fn flatten<'a>(node: &'a Node, arena: &mut Vec<Flat<'a>>) -> Result<usize> {
    let idx = arena.len();
    arena.push(Flat {
        node,
        kids: Vec::new(),
        group: 0,
        offset: 0,
        size: 0,
    });
    if let Content::Dir(children) = &node.content {
        let mut order: Vec<&Node> = children.iter().collect();
        order.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        let mut kids = Vec::with_capacity(order.len());
        let mut prev: Option<&str> = None;
        for child in order {
            if prev == Some(child.name.as_str()) {
                return Err(Error::AlreadyExists {
                    name: child.name.clone(),
                });
            }
            prev = Some(&child.name);
            kids.push(flatten(child, arena)?);
        }
        if let Some(slot) = arena.get_mut(idx) {
            slot.kids = kids;
        }
    }
    Ok(idx)
}

/// Encodes `root` (a folder) into `out`, which must be empty and seekable.
///
/// Refuses what the format cannot hold: a file over 16 MiB, a name over 252
/// bytes, a user over 16 bits, a group over 8 bits, an image over 256 MiB.
pub fn encode<W: Read + Write + Seek>(root: &Node, options: &Options, out: &mut W) -> Result<()> {
    if !(512..=65536).contains(&options.block_size) || !options.block_size.is_power_of_two() {
        return Err(refuse(
            "cramfs block size must be a power of two from 512 to 65536",
        ));
    }
    if options.name.len() > 15 {
        return Err(refuse("cramfs volume names are at most 15 bytes"));
    }
    if !matches!(root.content, Content::Dir(_)) {
        return Err(refuse("the root of a cramfs image is a folder"));
    }
    let order = options.order;
    let base = if options.padded { PADDED_AT } else { 0 };
    let mut arena = Vec::new();
    flatten(root, &mut arena)?;

    // Folder groups: the root's first, then the others in depth-first order.
    let mut cursor = base.saturating_add(SUPER_LEN).saturating_add(INODE_LEN);
    let mut dfs = Vec::new();
    let mut stack = vec![0usize];
    while let Some(i) = stack.pop() {
        dfs.push(i);
        if let Some(f) = arena.get(i) {
            stack.extend(f.kids.iter().rev().copied().filter(|&k| {
                arena
                    .get(k)
                    .is_some_and(|c| matches!(c.node.content, Content::Dir(_)))
            }));
        }
    }
    let mut files = 0u32;
    for &i in &dfs {
        let kids = arena.get(i).map(|f| f.kids.clone()).unwrap_or_default();
        let mut bytes = 0u64;
        for &k in &kids {
            let name = arena
                .get(k)
                .map(|c| c.node.name.clone())
                .unwrap_or_default();
            bytes = bytes.saturating_add(entry_len(&name)?);
        }
        let size = u32::try_from(bytes)
            .map_err(|_| refuse("a cramfs folder is at most 16 MiB of entries"))?;
        if size > 0x00ff_ffff {
            return Err(refuse("a cramfs folder is at most 16 MiB of entries"));
        }
        if let Some(f) = arena.get_mut(i) {
            f.size = size;
            f.group = if size == 0 { 0 } else { cursor };
        }
        cursor = cursor.saturating_add(bytes);
        files = files.saturating_add(u32::try_from(kids.len()).unwrap_or(u32::MAX));
    }
    files = files.saturating_add(1);

    // Data: every file and link in the same depth-first order.
    out.seek(SeekFrom::Start(0)).map_err(io)?;
    out.write_all(&vec![
        0u8;
        usize::try_from(cursor)
            .map_err(|_| refuse("image too large"))?
    ])
    .map_err(io)?;
    let bs = u64::from(options.block_size);
    let mut total_blocks = 0u32;
    let mut order_all: Vec<usize> = Vec::new();
    for &i in &dfs {
        if let Some(f) = arena.get(i) {
            order_all.extend(f.kids.iter().copied().filter(|&k| {
                arena
                    .get(k)
                    .is_some_and(|c| !matches!(c.node.content, Content::Dir(_)))
            }));
        }
    }
    for &i in &order_all {
        let Some(f) = arena.get(i) else { continue };
        let data = match &f.node.content {
            Content::File(d) => d.clone(),
            Content::Link(t) => Data::Bytes(Arc::from(t.as_bytes())),
            _ => continue,
        };
        let size = data.len();
        if size > MAX_FILE_SIZE {
            return Err(refuse("a cramfs file is at most 16 MiB"));
        }
        if size == 0 {
            continue;
        }
        let nblocks = size.div_ceil(bs);
        let start = cursor.div_ceil(4).saturating_mul(4);
        out.seek(SeekFrom::Start(cursor)).map_err(io)?;
        out.write_all(&vec![
            0u8;
            usize::try_from(start.saturating_sub(cursor))
                .unwrap_or(0)
        ])
        .map_err(io)?;
        let ptrs_at = start;
        let mut pos = ptrs_at.saturating_add(nblocks.saturating_mul(4));
        out.seek(SeekFrom::Start(pos)).map_err(io)?;
        let mut ptrs = Vec::with_capacity(usize::try_from(nblocks).unwrap_or(0).saturating_mul(4));
        let mut buf = vec![0u8; usize::try_from(bs).unwrap_or(4096)];
        for b in 0..nblocks {
            let mut stored = false;
            let mut copied = false;
            if let Data::Raw(raw) = &data
                && u64::from(raw.block_size()) == bs
            {
                let rb = raw.raw_block(b)?;
                // A hole is kept only where the new image allows holes.
                if !rb.bytes.is_empty() || options.holes {
                    out.write_all(&rb.bytes).map_err(io)?;
                    pos = pos.saturating_add(u64::try_from(rb.bytes.len()).unwrap_or(0));
                    stored = rb.uncompressed;
                    copied = true;
                }
            }
            if !copied {
                let at = b.saturating_mul(bs);
                let n = usize::try_from(size.saturating_sub(at).min(bs)).unwrap_or(0);
                let chunk = buf.get_mut(..n).ok_or(Error::InvalidCursor)?;
                data.read(at, chunk)?;
                if !(options.holes && chunk.iter().all(|&x| x == 0)) {
                    let packed = miniz_oxide::deflate::compress_to_vec_zlib(chunk, 9);
                    out.write_all(&packed).map_err(io)?;
                    pos = pos.saturating_add(u64::try_from(packed.len()).unwrap_or(0));
                }
            }
            if pos > MAX_IMAGE_SIZE {
                return Err(refuse("a cramfs image is at most 256 MiB"));
            }
            let flag = if stored { PTR_UNCOMPRESSED } else { 0 };
            ptrs.extend_from_slice(
                &order.put32((u32::try_from(pos).unwrap_or(0) & PTR_MASK) | flag),
            );
        }
        out.seek(SeekFrom::Start(ptrs_at)).map_err(io)?;
        out.write_all(&ptrs).map_err(io)?;
        total_blocks = total_blocks.saturating_add(u32::try_from(nblocks).unwrap_or(0));
        cursor = pos;
        if let Some(f) = arena.get_mut(i) {
            f.offset = ptrs_at;
        }
    }
    // Images are whole pages: the loop device and fsck.cramfs refuse a ragged end.
    let end = cursor.div_ceil(4096).saturating_mul(4096);
    if end > MAX_IMAGE_SIZE {
        return Err(refuse("a cramfs image is at most 256 MiB"));
    }
    out.seek(SeekFrom::Start(cursor)).map_err(io)?;
    out.write_all(&vec![
        0u8;
        usize::try_from(end.saturating_sub(cursor))
            .unwrap_or(0)
    ])
    .map_err(io)?;

    // The inodes and names, now that every offset is known.
    let inode_of = |f: &Flat<'_>, arena: &[Flat<'_>]| -> Result<(Inode, u32)> {
        let node = f.node;
        if node.uid > 0xffff {
            return Err(refuse("a cramfs user ID is 16 bits"));
        }
        if node.gid > 0xff {
            return Err(refuse("a cramfs group ID is 8 bits"));
        }
        let (size, offset) = match &node.content {
            Content::Dir(_) => (f.size, f.group),
            Content::File(d) => (u32::try_from(d.len()).unwrap_or(0), f.offset),
            Content::Link(t) => (u32::try_from(t.len()).unwrap_or(0), f.offset),
            Content::Special { rdev } => (*rdev, 0),
        };
        let _ = arena;
        let mode = node.type_bits() | (node.mode & 0o7777);
        let name = if node.name.is_empty() {
            0
        } else {
            name_len(&node.name)?
        };
        Ok((
            Inode {
                mode,
                uid: u16::try_from(node.uid).unwrap_or(0),
                size,
                gid: u8::try_from(node.gid).unwrap_or(0),
                name_len: name,
                offset,
            },
            0,
        ))
    };
    for &i in &dfs {
        let Some(dir) = arena.get(i) else { continue };
        if dir.group == 0 {
            continue;
        }
        let mut entries = Vec::new();
        for &k in &dir.kids {
            let Some(child) = arena.get(k) else { continue };
            let (inode, _) = inode_of(child, &arena)?;
            entries.extend_from_slice(&inode.encode(order));
            let mut name = child.node.name.clone().into_bytes();
            name.resize(usize::try_from(inode.name_len).unwrap_or(0), 0);
            entries.extend_from_slice(&name);
        }
        out.seek(SeekFrom::Start(dir.group)).map_err(io)?;
        out.write_all(&entries).map_err(io)?;
    }
    let root_flat = arena.first().ok_or(Error::InvalidCursor)?;
    let (root_inode, _) = inode_of(root_flat, &arena)?;
    out.seek(SeekFrom::Start(base.saturating_add(SUPER_LEN)))
        .map_err(io)?;
    out.write_all(&root_inode.encode(order)).map_err(io)?;

    // The superblock last, with the CRC.
    let flags =
        Flags::VERSION_2 | Flags::SORTED_DIRS | if options.holes { Flags::HOLES } else { 0 };
    let mut sb = Vec::with_capacity(64);
    sb.extend_from_slice(&order.put32(MAGIC));
    sb.extend_from_slice(&order.put32(u32::try_from(end).unwrap_or(0)));
    sb.extend_from_slice(&order.put32(flags));
    sb.extend_from_slice(&order.put32(0));
    sb.extend_from_slice(SIGNATURE);
    for v in [0, options.edition, total_blocks, files] {
        sb.extend_from_slice(&order.put32(v));
    }
    let mut name = options.name.clone().into_bytes();
    name.resize(16, 0);
    sb.extend_from_slice(&name);
    out.seek(SeekFrom::Start(base)).map_err(io)?;
    out.write_all(&sb).map_err(io)?;
    // The CRC covers the image from the superblock, with its own field zero.
    out.seek(SeekFrom::Start(base)).map_err(io)?;
    let mut crc = 0u32;
    let mut left = end.saturating_sub(base);
    let mut buf = vec![0u8; 1 << 20];
    while left > 0 {
        let n = usize::try_from(left.min(buf.len() as u64)).unwrap_or(0);
        let chunk = buf.get_mut(..n).ok_or(Error::InvalidCursor)?;
        out.read_exact(chunk).map_err(io)?;
        crc = crc32(crc, chunk);
        left = left.saturating_sub(n as u64);
    }
    out.seek(SeekFrom::Start(base.saturating_add(32)))
        .map_err(io)?;
    out.write_all(&order.put32(crc)).map_err(io)?;
    out.flush().map_err(io)?;
    Ok(())
}

fn io(source: std::io::Error) -> Error {
    Error::Io {
        context: atlas_fs_core::error::IoContext::Write { offset: 0, len: 0 },
        source,
    }
}

// ---- Reading an encoded image back (Y5 A6) ---------------------------------------------------------

impl Data {
    /// The length and a hash of the file's bytes, read in full in 1 MiB pieces.
    pub fn fingerprint(&self) -> Result<atlas_fs_core::verify::Fingerprint> {
        let total = self.len();
        let mut prints = atlas_fs_core::verify::Fingerprinter::new();
        let mut buf = vec![0u8; usize::try_from(total.min(1 << 20)).unwrap_or(1 << 20)];
        let mut at = 0u64;
        while at < total {
            let want =
                usize::try_from(total.saturating_sub(at)).map_or(buf.len(), |n| n.min(buf.len()));
            let part = buf.get_mut(..want).ok_or(Error::OutOfBounds {
                offset: at,
                len: want as u64,
                size: total,
            })?;
            self.read(at, part)?;
            prints.update(part);
            at = at.saturating_add(want as u64);
        }
        Ok(prints.finish())
    }
}

fn differs(path: &str, what: &str) -> Error {
    Error::VerifyFailed {
        name: if path.is_empty() {
            "/".into()
        } else {
            path.into()
        },
        reason: format!("the rebuilt image differs: {what}").into(),
    }
}

/// Checks that `written` (the tree read back from an image just encoded from `expected`) is
/// `expected`: every name, kind, mode, owner and link target, and every file's length and bytes.
/// The first difference is [`Error::VerifyFailed`] naming the path. A rebuild rewrites every inode,
/// so every node is compared, not only the changed ones.
pub fn verify_written(expected: &Node, written: &Node) -> Result<()> {
    verify_node(expected, written, "")
}

fn verify_node(e: &Node, w: &Node, path: &str) -> Result<()> {
    let special = matches!(e.content, Content::Special { .. });
    let mask = if special { 0xffff } else { 0o7777 };
    if (e.mode & mask) != (w.mode & mask) {
        return Err(differs(
            path,
            &format!("mode {:o} was written, {:o} read back", e.mode, w.mode),
        ));
    }
    if e.uid != w.uid || e.gid != w.gid {
        return Err(differs(path, "the owner"));
    }
    match (&e.content, &w.content) {
        (Content::File(a), Content::File(b)) => {
            if a.len() != b.len() {
                return Err(differs(
                    path,
                    &format!("{} bytes were written, {} read back", a.len(), b.len()),
                ));
            }
            let fb = b
                .fingerprint()
                .map_err(|e| differs(path, &format!("it could not be read back: {e}")))?;
            if a.fingerprint()? != fb {
                return Err(differs(
                    path,
                    "the bytes read back are not the bytes written",
                ));
            }
        }
        (Content::Link(a), Content::Link(b)) if a == b => {}
        (Content::Special { rdev: a }, Content::Special { rdev: b }) if a == b => {}
        (Content::Dir(a), Content::Dir(b)) => {
            fn sorted(kids: &[Node]) -> Vec<&Node> {
                let mut v: Vec<&Node> = kids.iter().collect();
                v.sort_by(|x, y| x.name.cmp(&y.name));
                v
            }
            let (a, b) = (sorted(a), sorted(b));
            for pair in a.iter().zip(&b) {
                let child = format!("{path}/{}", pair.0.name);
                if pair.0.name != pair.1.name {
                    return Err(differs(&child, "a different name was read back"));
                }
                verify_node(pair.0, pair.1, &child)?;
            }
            if a.len() != b.len() {
                let longer = if a.len() > b.len() { &a } else { &b };
                let name = longer
                    .get(a.len().min(b.len()))
                    .map_or("", |n| n.name.as_str());
                return Err(differs(
                    &format!("{path}/{name}"),
                    if a.len() > b.len() {
                        "it was not read back"
                    } else {
                        "it was not written"
                    },
                ));
            }
        }
        _ => return Err(differs(path, "the kind of the entry")),
    }
    Ok(())
}
