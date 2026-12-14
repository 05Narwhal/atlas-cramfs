// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Synthetic images and the fuzz entry point.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::unwrap_used
)]

use std::io::Cursor;
use std::sync::Arc;

use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NodeId, NodeKind, Stream};
use atlas_fs_core::io::block::MemSource;

use crate::build::{Content, Data, Node, Options, encode};
use crate::{ByteOrder, mount};

/// Bytes that compress and do not repeat a block.
pub fn pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from((i * 7 + i / 251) % 256).unwrap_or(0))
        .collect()
}

/// A small tree: a file of several blocks with a zero block, an empty file, a
/// folder, a link and a device node.
pub fn sample_tree() -> Node {
    let mut big = pattern(9000);
    if let Some(b) = big.get_mut(4096..8192) {
        b.fill(0);
    }
    Node::dir(
        "",
        0o755,
        vec![
            Node::file("big.bin", 0o644, Data::Bytes(big.into())),
            Node::file("empty", 0o600, Data::Bytes(Arc::from(&b""[..]))),
            Node::dir(
                "sub",
                0o700,
                vec![Node::file(
                    "inner.txt",
                    0o644,
                    Data::Bytes(Arc::from(&b"hello"[..])),
                )],
            ),
            Node::link("ln", "sub/inner.txt"),
            Node {
                name: "null".into(),
                mode: 0o20666,
                uid: 0,
                gid: 0,
                content: Content::Special { rdev: 0x0103 },
            },
        ],
    )
}

/// The sample tree encoded with `options`.
pub fn image(options: &Options) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    encode(&sample_tree(), options, &mut out).expect("sample image");
    out.into_inner()
}

/// The images used as fuzz seeds.
pub fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    let little = Options::default();
    vec![
        ("cramfs-little", image(&little)),
        (
            "cramfs-big",
            image(&Options {
                order: ByteOrder::Big,
                ..Options::default()
            }),
        ),
        (
            "cramfs-holes",
            image(&Options {
                holes: true,
                ..Options::default()
            }),
        ),
        (
            "cramfs-padded",
            image(&Options {
                padded: true,
                ..Options::default()
            }),
        ),
    ]
}

/// Mounts `data` and walks and reads everything reachable. Never panics.
pub fn fuzz_open(data: &[u8]) {
    let Ok(fs) = mount(Arc::new(MemSource::new(data.to_vec()))) else {
        return;
    };
    let mut stack = vec![fs.root()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(mut stream) = fs.read_dir(dir) else {
            continue;
        };
        let mut batch = DirBatch::new();
        loop {
            batch.clear();
            let progress = stream.next_batch(&mut batch, 64);
            for e in batch.iter() {
                seen = seen.saturating_add(1);
                if seen > 20_000 {
                    return;
                }
                let _ = fs.metadata(e.node);
                match e.kind {
                    NodeKind::Directory => stack.push(NodeId(e.node.0)),
                    NodeKind::File => {
                        if let Ok(src) = fs.open(e.node, Stream::Data) {
                            let n = src.len().min(1 << 16);
                            let mut buf = vec![0u8; usize::try_from(n).unwrap_or(0)];
                            let _ = src.read_at(0, &mut buf);
                        }
                    }
                    _ => {}
                }
            }
            if !matches!(progress, Ok(DirProgress::More)) {
                break;
            }
        }
    }
    let _ = fs.verify_crc();
}

/// One line per node of a mounted image: kind, path, permission bits, size, link
/// target or CRC-32. `None` when the walk cannot finish (an error, or too much).
fn digest(fs: &crate::Cramfs) -> Option<Vec<String>> {
    use std::fmt::Write as _;
    let mut out = Vec::new();
    let mut stack = vec![(fs.root(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let mut stream = fs.read_dir(dir).ok()?;
        let mut batch = DirBatch::new();
        loop {
            batch.clear();
            let progress = stream.next_batch(&mut batch, 64).ok()?;
            for e in batch.iter() {
                if out.len() > 20_000 {
                    return None;
                }
                let path = format!("{rel}/{}", e.name);
                let meta = fs.metadata(e.node).ok()?;
                let mode = meta.owner.map_or(0, |o| o.mode) & 0o7777;
                let mut line = format!("{:?} {path} {mode:o}", e.kind);
                match e.kind {
                    NodeKind::Directory => stack.push((e.node, path)),
                    NodeKind::Symlink => {
                        let _ = write!(line, " {}", meta.link_target.unwrap_or_default());
                    }
                    NodeKind::File => {
                        let src = fs.open(e.node, Stream::Data).ok()?;
                        let mut buf = vec![0u8; usize::try_from(src.len()).ok()?];
                        src.read_at(0, &mut buf).ok()?;
                        let _ = write!(line, " {} {:08x}", buf.len(), crate::crc32(0, &buf));
                    }
                    NodeKind::Other => {}
                }
                out.push(line);
            }
            if !matches!(progress, DirProgress::More) {
                break;
            }
        }
    }
    out.sort();
    Some(out)
}

/// Mounts `data`; if it mounts and its tree fits, encodes the tree again with
/// the image's own options (the stored blocks are copied) and with 8 KiB
/// blocks (they are recompressed), and checks that each result reads exactly
/// as the original. Never panics.
pub fn fuzz_rebuild(data: &[u8]) {
    let Ok(fs) = mount(Arc::new(MemSource::new(data.to_vec()))) else {
        return;
    };
    let Ok(tree) = fs.tree() else { return };
    let Some(before) = digest(&fs) else { return };
    let own = Options {
        order: fs.byte_order(),
        block_size: fs.block_size(),
        holes: fs.flags().has(crate::Flags::HOLES),
        padded: fs.base() != 0,
        name: fs.name().chars().take(15).collect(),
        edition: 0,
    };
    for options in [
        own.clone(),
        Options {
            block_size: 8192,
            holes: !own.holes,
            ..own
        },
    ] {
        let mut out = Cursor::new(Vec::new());
        if encode(&tree, &options, &mut out).is_err() {
            continue;
        }
        let again = mount(Arc::new(MemSource::new(out.into_inner())))
            .expect("an image this crate wrote does not mount");
        assert!(again.verify_crc().unwrap_or(false), "rebuilt crc");
        let after = digest(&again).expect("a rebuilt image does not read");
        assert_eq!(before, after, "a rebuilt image reads differently");
    }
}
