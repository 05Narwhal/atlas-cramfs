// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.
//! What this crate can do, as data (Y5 A1). The README table is generated from it;
//! `tests/capabilities.rs` fails when the two drift apart.

use atlas_fs_core::capability::{Capabilities, Cell, Feature as F, Kind, Level as L};

const CRAMFS_READ: &[Cell] = &[
    Cell::new(F::Browse, L::GeneratedImages).proof("doc:tools/y5/diff-check.sh").note("mkfs.cramfs images (little-endian, no big file: the format stops at 16 MiB); both byte orders and the padded form are read, not differentially checked"),
    Cell::new(F::ReadData, L::GeneratedImages).proof("doc:tools/y5/diff-check.sh"),
    Cell::new(F::Compression, L::GeneratedImages).proof("doc:tools/y5/diff-check.sh"),
    Cell::new(F::SymLinks, L::Implemented),
    Cell::new(F::Metadata, L::Implemented).note("no timestamps: the format has none"),
    Cell::new(F::Journal, L::NotApplicable),
    Cell::new(F::Xattrs, L::NotApplicable),
    Cell::new(F::HardLinks, L::NotApplicable),
];

const CRAMFS_WRITE: &[Cell] = &[
    Cell::new(F::Create, L::GeneratedImages)
        .proof("release:SquashFS and cramfs rebuild")
        .note("the image is rebuilt whole and swapped in (Apply)"),
    Cell::new(F::Rename, L::GeneratedImages).proof("release:SquashFS and cramfs rebuild"),
    Cell::new(F::Remove, L::GeneratedImages).proof("release:SquashFS and cramfs rebuild"),
    Cell::new(F::Overwrite, L::GeneratedImages).proof("release:SquashFS and cramfs rebuild"),
    Cell::new(F::CrashSafety, L::GeneratedImages)
        .proof("release:SquashFS and cramfs rebuild")
        .note("cuts are sampled every 61st byte"),
    Cell::new(F::VerifyAfterWrite, L::Implemented)
        .proof("test:a_rebuilt_cramfs_that_reads_back_wrong_names_the_file_and_leaves_the_original")
        .note("Apply reads the rebuilt image back (every entry and every file) before it replaces the original; a copy into the pending overlay is not read back, it reads from its own source"),
];

/// What this crate reads and writes, per feature, and how each is known.
pub const CAPABILITIES: &[Capabilities] = &[
    Capabilities::new("cramfs", "cramfs", Kind::Filesystem, CRAMFS_READ, CRAMFS_WRITE)
        .crate_name("atlas-cramfs")
        .limits(&[
        "Images over 256 MiB with shifted offsets and execute-in-place pointers are not read; the encoder refuses a file over 16 MiB and a name over 252 bytes.",
        ]),
];
