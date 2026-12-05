// SPDX-License-Identifier: GPL-3.0-or-later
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
