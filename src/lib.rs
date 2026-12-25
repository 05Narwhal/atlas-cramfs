// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Read cramfs images, and encode a new one.
//!
//! cramfs is a small read-only format for embedded systems: a 64-byte
//! superblock, 12-byte inodes with the names after them, and file data in
//! zlib-compressed blocks reached through an array of block end offsets. This
//! crate reads both byte orders, the padded form (superblock at byte 512), any
//! block size (the image does not record it, so [`mount`] finds it and
//! [`mount_with`] takes it) and explicit holes.
//!
//! Every length, offset and count read from the image is validated before use;
//! the readers return errors and never panic.
//!
//! [`Cramfs`] reads an image as an `atlas-fs-core`
//! [`FileSystem`](atlas_fs_core::fs::FileSystem); [`build`] encodes a new one. The guide
//! below covers each topic.
#![doc = include_str!("../docs/guide.md")]
#![forbid(unsafe_code)]
#![warn(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::unwrap_used
)]
#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]

pub mod build;
mod format;
mod read;
#[cfg(any(test, feature = "test-util"))]
pub mod testkit;
#[cfg(test)]
mod tests;

pub use format::{ByteOrder, Flags, MAX_FILE_SIZE, MAX_IMAGE_SIZE, MAX_NAME_LEN, crc32};
pub use read::{Cramfs, MountOptions, RawBlock, RawFile, mount, mount_with};

mod capabilities;
pub use capabilities::CAPABILITIES;
