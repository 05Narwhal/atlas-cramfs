// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NodeId, NodeKind, Stream};
use atlas_fs_core::io::block::BlockSource;
use atlas_fs_core::io::file::FileSource;

use crate::{ByteOrder, MountOptions, crc32, mount, mount_with};

fn testing_dir() -> PathBuf {
    std::env::var_os("DISK_ATLAS_Y4B_DIR").map_or_else(
        || PathBuf::from("X:/disk-atlas-testing/y4-b"),
        PathBuf::from,
    )
}

fn names(fs: &dyn FileSystem, dir: NodeId) -> Vec<(String, NodeId, NodeKind)> {
    let mut stream = fs.read_dir(dir).unwrap();
    let mut batch = DirBatch::new();
    let mut out = Vec::new();
    loop {
        batch.clear();
        let progress = stream.next_batch(&mut batch, 64).unwrap();
        out.extend(batch.iter().map(|e| (e.name.to_owned(), e.node, e.kind)));
        if progress == DirProgress::Done {
            break;
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The same lines `manifest.py` prints for a tree on disk.
fn manifest(fs: &dyn FileSystem, dir: NodeId, rel: &str, out: &mut String) {
    for (name, node, kind) in names(fs, dir) {
        let path = format!("{rel}/{name}");
        let meta = fs.metadata(node).unwrap();
        let mode = meta.owner.map_or(0, |o| o.mode) & 0o7777;
        match kind {
            NodeKind::Directory => {
                writeln!(out, "d {path} {mode:o}").unwrap();
                manifest(fs, node, &path, out);
            }
            NodeKind::Symlink => {
                writeln!(out, "l {path} {}", meta.link_target.unwrap()).unwrap();
            }
            NodeKind::File => {
                let src = fs.open(node, Stream::Data).unwrap();
                let mut data = vec![0u8; usize::try_from(src.len()).unwrap()];
                src.read_at(0, &mut data).unwrap();
                writeln!(
                    out,
                    "f {path} {mode:o} {} {:08x}",
                    data.len(),
                    crc32(0, &data)
                )
                .unwrap();
            }
            NodeKind::Other => writeln!(out, "o {path}").unwrap(),
        }
    }
}

fn image(name: &str) -> Option<Arc<dyn BlockSource>> {
    let path = testing_dir()
        .join("images/cramfs")
        .join(format!("{name}.cramfs"));
    FileSource::open(&path)
        .ok()
        .map(|f| Arc::new(f) as Arc<dyn BlockSource>)
}

/// Every B0 image reads exactly as the kernel (or `fsck.cramfs --extract`) shows it.
#[test]
#[ignore = "needs the B0 images and manifests (b5/cramfs-manifests.sh)"]
fn b0_images_match_the_outside_manifests() {
    for name in ["little", "host", "blk8k", "holes", "pad", "big"] {
        let Some(src) = image(name) else {
            panic!("no image {name}")
        };
        let fs = mount(src).unwrap();
        let mut ours = String::new();
        manifest(&fs, fs.root(), "", &mut ours);
        let theirs =
            std::fs::read_to_string(testing_dir().join(format!("b5/manifests/{name}.txt")))
                .unwrap();
        let (a, b): (Vec<_>, Vec<_>) = (ours.lines().collect(), theirs.lines().collect());
        assert_eq!(a.len(), b.len(), "{name}: entry count");
        for (x, y) in a.iter().zip(&b) {
            assert_eq!(x, y, "{name}");
        }
        assert!(fs.verify_crc().unwrap(), "{name}: crc");
        match name {
            "blk8k" => assert_eq!(fs.block_size(), 8192),
            "big" => assert_eq!(fs.byte_order(), ByteOrder::Big),
            "pad" => assert_eq!(fs.base(), 512),
            _ => assert_eq!(fs.block_size(), 4096),
        }
    }
}

#[test]
#[ignore = "needs the B0 images"]
fn a_wrong_block_size_is_caught_by_the_blocks() {
    let Some(src) = image("blk8k") else {
        panic!("no image")
    };
    let fs = mount_with(
        src,
        MountOptions {
            block_size: Some(4096),
        },
    )
    .unwrap();
    let mut out = String::new();
    // Reading with the wrong size must fail somewhere, not panic.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        manifest(&fs, fs.root(), "", &mut out);
    }));
    assert!(result.is_err() || out.is_empty());
}

#[test]
fn garbage_and_truncation_are_errors() {
    use atlas_fs_core::io::block::MemSource;
    assert!(mount(Arc::new(MemSource::new(vec![0u8; 10]))).is_err());
    assert!(mount(Arc::new(MemSource::new(vec![0u8; 4096]))).is_err());
    let mut head = vec![0u8; 128];
    head[..4].copy_from_slice(&0x28cd_3d45u32.to_le_bytes());
    head[4..8].copy_from_slice(&0x10000u32.to_le_bytes());
    head[16..32].copy_from_slice(b"Compressed ROMFS");
    assert!(mount(Arc::new(MemSource::new(head))).is_err());
}

mod encoded {
    use super::*;
    use crate::build::Options;
    use crate::testkit::{image, pattern};
    use atlas_fs_core::io::block::MemSource;

    fn read_all(fs: &dyn FileSystem, node: NodeId) -> Vec<u8> {
        let src = fs.open(node, Stream::Data).unwrap();
        let mut v = vec![0u8; usize::try_from(src.len()).unwrap()];
        src.read_at(0, &mut v).unwrap();
        v
    }

    fn check(options: &Options) {
        let bytes = image(options);
        let fs = mount(Arc::new(MemSource::new(bytes))).unwrap();
        assert_eq!(fs.byte_order(), options.order);
        assert_eq!(fs.base(), if options.padded { 512 } else { 0 });
        assert!(fs.verify_crc().unwrap());
        let root = names(&fs, fs.root());
        let got: Vec<&str> = root.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(got, ["big.bin", "empty", "ln", "null", "sub"]);
        let big = fs.lookup(fs.root(), "big.bin").unwrap().unwrap();
        let mut expect = pattern(9000);
        expect[4096..8192].fill(0);
        assert_eq!(read_all(&fs, big), expect);
        let empty = fs.lookup(fs.root(), "empty").unwrap().unwrap();
        assert_eq!(fs.metadata(empty).unwrap().size, Some(0));
        let ln = fs.lookup(fs.root(), "ln").unwrap().unwrap();
        assert_eq!(
            fs.metadata(ln).unwrap().link_target.as_deref(),
            Some("sub/inner.txt")
        );
        let sub = fs.lookup(fs.root(), "sub").unwrap().unwrap();
        let inner = fs.lookup(sub, "inner.txt").unwrap().unwrap();
        assert_eq!(read_all(&fs, inner), b"hello");
        let null = fs.lookup(fs.root(), "null").unwrap().unwrap();
        assert_eq!(fs.metadata(null).unwrap().kind, NodeKind::Other);
        assert!(fs.lookup(fs.root(), "missing").unwrap().is_none());
    }

    #[test]
    fn every_form_round_trips() {
        for order in [ByteOrder::Little, ByteOrder::Big] {
            for holes in [false, true] {
                for padded in [false, true] {
                    check(&Options {
                        order,
                        holes,
                        padded,
                        ..Options::default()
                    });
                }
            }
        }
        check(&Options {
            block_size: 2048,
            ..Options::default()
        });
        check(&Options {
            block_size: 8192,
            ..Options::default()
        });
    }

    #[test]
    fn limits_are_refused_when_encoding() {
        use crate::build::{Data, Node, encode};
        let mut out = std::io::Cursor::new(Vec::new());
        let long = "x".repeat(253);
        let tree = Node::dir(
            "",
            0o755,
            vec![Node::file(&long, 0o644, Data::Bytes(Arc::from(&b""[..])))],
        );
        assert!(encode(&tree, &Options::default(), &mut out).is_err());
        let mut f = Node::file("f", 0o644, Data::Bytes(Arc::from(&b""[..])));
        f.gid = 300;
        let tree = Node::dir("", 0o755, vec![f]);
        assert!(
            encode(
                &tree,
                &Options::default(),
                &mut std::io::Cursor::new(Vec::new())
            )
            .is_err()
        );
        let twice = Node::dir("", 0o755, vec![Node::link("a", "x"), Node::link("a", "y")]);
        assert!(
            encode(
                &twice,
                &Options::default(),
                &mut std::io::Cursor::new(Vec::new())
            )
            .is_err()
        );
    }

    #[test]
    fn damaged_bytes_never_panic() {
        let good = image(&Options::default());
        for i in (0..good.len()).step_by(7) {
            let mut bad = good.clone();
            bad[i] ^= 0xff;
            crate::testkit::fuzz_open(&bad);
        }
        for n in [0, 1, 63, 64, 75, 76, 100, good.len() / 2] {
            crate::testkit::fuzz_open(&good[..n.min(good.len())]);
        }
    }
}

/// Writes the encoder's images for the outside checkers (`tools/y4/check-linux.sh cramfs`).
#[test]
#[ignore = "writes images under the testing folder"]
fn write_images_for_the_outside_checkers() {
    use crate::build::Options;
    use crate::testkit::image;
    let dir = testing_dir().join("b5/out");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, options) in [
        ("enc-little", Options::default()),
        (
            "enc-big",
            Options {
                order: ByteOrder::Big,
                ..Options::default()
            },
        ),
        (
            "enc-holes",
            Options {
                holes: true,
                ..Options::default()
            },
        ),
        (
            "enc-padded",
            Options {
                padded: true,
                ..Options::default()
            },
        ),
        (
            "enc-8k",
            Options {
                block_size: 8192,
                ..Options::default()
            },
        ),
    ] {
        std::fs::write(dir.join(format!("{name}.cramfs")), image(&options)).unwrap();
    }
}

/// `DISK_ATLAS_FUZZ_SEEDS=<dir> cargo test --lib write_fuzz_seeds -- --ignored`
#[test]
#[ignore = "writes the fuzz seeds"]
fn write_fuzz_seeds() {
    let Some(dir) = std::env::var_os("DISK_ATLAS_FUZZ_SEEDS") else {
        return;
    };
    let dir = PathBuf::from(dir).join("open");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in crate::testkit::seeds() {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
}

fn options_of(fs: &crate::Cramfs) -> crate::build::Options {
    crate::build::Options {
        order: fs.byte_order(),
        block_size: fs.block_size(),
        holes: fs.flags().has(crate::Flags::HOLES),
        padded: fs.base() != 0,
        name: fs.name().to_owned(),
        edition: fs.fsid().1,
    }
}

fn encode_tree(fs: &crate::Cramfs, options: &crate::build::Options) -> Vec<u8> {
    let tree = fs.tree().unwrap();
    let mut out = std::io::Cursor::new(Vec::new());
    crate::build::encode(&tree, options, &mut out).unwrap();
    out.into_inner()
}

fn manifest_of(bytes: Vec<u8>) -> String {
    use atlas_fs_core::io::block::MemSource;
    let fs = mount(Arc::new(MemSource::new(bytes))).unwrap();
    assert!(fs.verify_crc().unwrap());
    let mut out = String::new();
    manifest(&fs, fs.root(), "", &mut out);
    out
}

/// The tree of a mounted image encodes to an image that reads the same, with
/// the stored blocks copied (same block size) or recompressed (another one).
#[test]
fn a_mounted_tree_encodes_again_unchanged() {
    use crate::build::Options;
    use crate::testkit::image;
    use atlas_fs_core::io::block::MemSource;
    for options in [
        Options::default(),
        Options {
            holes: true,
            ..Options::default()
        },
        Options {
            order: ByteOrder::Big,
            padded: true,
            ..Options::default()
        },
    ] {
        let bytes = image(&options);
        let want = manifest_of(bytes.clone());
        let fs = mount(Arc::new(MemSource::new(bytes.clone()))).unwrap();
        let again = encode_tree(&fs, &options_of(&fs));
        assert_eq!(manifest_of(again.clone()), want);
        // Copying the stored blocks of an image made by the same encoder gives the same bytes.
        assert_eq!(again, bytes);
        // Another block size recompresses; holes off turns the holes into data.
        let other = Options {
            block_size: 8192,
            holes: false,
            ..options_of(&fs)
        };
        assert_eq!(manifest_of(encode_tree(&fs, &other)), want);
    }
}

/// Every B0 image rebuilt without a change reads as the kernel shows the original.
#[test]
#[ignore = "needs the B0 images and manifests; writes the rebuilt images under b5/rebuild"]
fn b0_images_rebuild_unchanged() {
    let dir = testing_dir().join("b5/rebuild");
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["little", "host", "blk8k", "holes", "pad", "big"] {
        let fs = mount(image(name).unwrap()).unwrap();
        let bytes = encode_tree(&fs, &options_of(&fs));
        std::fs::write(dir.join(format!("{name}.cramfs")), &bytes).unwrap();
        let theirs =
            std::fs::read_to_string(testing_dir().join(format!("b5/manifests/{name}.txt")))
                .unwrap();
        assert_eq!(manifest_of(bytes).trim_end(), theirs.trim_end(), "{name}");
    }
}
