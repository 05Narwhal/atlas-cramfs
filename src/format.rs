// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! The on-disk records: the superblock and the 12-byte inode.

use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};

pub(crate) const STRUCTURE: &str = "cramfs";
/// The magic number in the image's own byte order.
pub(crate) const MAGIC: u32 = 0x28cd_3d45;
pub(crate) const SIGNATURE: &[u8; 16] = b"Compressed ROMFS";
pub(crate) const SUPER_LEN: u64 = 64;
pub(crate) const INODE_LEN: u64 = 12;
/// The offset of a padded image's superblock (`mkfs.cramfs -p`).
pub(crate) const PADDED_AT: u64 = 512;

/// The largest file: the inode's size field is 24 bits wide.
pub const MAX_FILE_SIZE: u64 = (1 << 24) - 1;
/// The largest image: inode offsets are 26 bits of 4-byte units.
pub const MAX_IMAGE_SIZE: u64 = 1 << 28;
/// The longest name: a 6-bit count of 4-byte units.
pub const MAX_NAME_LEN: usize = 252;

pub(crate) const PTR_UNCOMPRESSED: u32 = 1 << 31;
pub(crate) const PTR_DIRECT: u32 = 1 << 30;
pub(crate) const PTR_MASK: u32 = (1 << 30) - 1;

/// Superblock feature flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Flags(
    /// The bits as the superblock stores them; the constants of this type name them.
    pub u32,
);

impl Flags {
    /// Version 2 of the format (the `fsid` block is valid).
    pub const VERSION_2: u32 = 0x1;
    /// Every directory is sorted by name.
    pub const SORTED_DIRS: u32 = 0x2;
    /// Blocks of zeros are stored as zero-length blocks.
    pub const HOLES: u32 = 0x100;
    /// The image has the wrong signature on purpose (old tools).
    pub const WRONG_SIGNATURE: u32 = 0x200;
    /// Offsets are shifted (images over 256 MiB). Not supported.
    pub const SHIFTED_ROOT_OFFSET: u32 = 0x400;
    /// Blocks may be direct pointers (execute in place). Not supported.
    pub const EXT_BLOCK_POINTERS: u32 = 0x800;
    /// The flags this crate reads.
    pub const KNOWN: u32 =
        Self::VERSION_2 | Self::SORTED_DIRS | Self::HOLES | Self::WRONG_SIGNATURE;

    /// True when `bit` is set.
    pub const fn has(self, bit: u32) -> bool {
        self.0 & bit != 0
    }
}

/// The byte order of an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteOrder {
    /// Little endian: what `mkfs.cramfs` writes on x86 and ARM.
    Little,
    /// Big endian: `mkfs.cramfs -N big`. Linux refuses it on a little-endian host.
    Big,
}

impl ByteOrder {
    pub(crate) fn u32(self, b: &[u8]) -> u32 {
        let a = [
            b.first().copied().unwrap_or(0),
            b.get(1).copied().unwrap_or(0),
            b.get(2).copied().unwrap_or(0),
            b.get(3).copied().unwrap_or(0),
        ];
        match self {
            Self::Little => u32::from_le_bytes(a),
            Self::Big => u32::from_be_bytes(a),
        }
    }

    pub(crate) fn u16(self, b: &[u8]) -> u16 {
        let a = [
            b.first().copied().unwrap_or(0),
            b.get(1).copied().unwrap_or(0),
        ];
        match self {
            Self::Little => u16::from_le_bytes(a),
            Self::Big => u16::from_be_bytes(a),
        }
    }

    pub(crate) fn put32(self, v: u32) -> [u8; 4] {
        match self {
            Self::Little => v.to_le_bytes(),
            Self::Big => v.to_be_bytes(),
        }
    }

    pub(crate) fn put16(self, v: u16) -> [u8; 2] {
        match self {
            Self::Little => v.to_le_bytes(),
            Self::Big => v.to_be_bytes(),
        }
    }
}

/// The 64-byte superblock.
#[derive(Debug, Clone)]
pub(crate) struct Super {
    pub order: ByteOrder,
    /// Where the superblock starts: 0, or 512 for a padded image.
    pub base: u64,
    /// The image size the superblock records.
    pub size: u64,
    pub flags: Flags,
    pub crc: u32,
    pub edition: u32,
    pub blocks: u32,
    pub files: u32,
    pub name: String,
}

pub(crate) fn corrupt(location: Location, kind: CorruptKind) -> Error {
    Corruption::new(STRUCTURE, location, kind).into()
}

pub(crate) fn invalid(at: u64, field: &'static str, value: u64) -> Error {
    corrupt(
        Location::Byte(at),
        CorruptKind::InvalidValue { field, value },
    )
}

pub(crate) fn out_of_range(
    at: u64,
    field: &'static str,
    value: u64,
    limit_name: &'static str,
    limit: u64,
) -> Error {
    corrupt(
        Location::Byte(at),
        CorruptKind::OutOfRange {
            field,
            value,
            limit_name,
            limit,
        },
    )
}

impl Super {
    /// Parses the superblock at `base`; `head` holds its 64 bytes.
    pub(crate) fn parse(head: &[u8], base: u64) -> Result<Self> {
        let magic_le = u32::from_le_bytes([
            head.first().copied().unwrap_or(0),
            head.get(1).copied().unwrap_or(0),
            head.get(2).copied().unwrap_or(0),
            head.get(3).copied().unwrap_or(0),
        ]);
        let order = if magic_le == MAGIC {
            ByteOrder::Little
        } else if magic_le.swap_bytes() == MAGIC {
            ByteOrder::Big
        } else {
            return Err(corrupt(
                Location::Byte(base),
                CorruptKind::BadSignature {
                    expected: u64::from(MAGIC),
                    found: u64::from(magic_le),
                },
            ));
        };
        let word = |i: usize| order.u32(head.get(i..i.saturating_add(4)).unwrap_or(&[]));
        let flags = Flags(word(8));
        if flags.has(Flags::SHIFTED_ROOT_OFFSET) || flags.has(Flags::EXT_BLOCK_POINTERS) {
            return Err(Error::Unsupported(
                "cramfs with shifted offsets or direct block pointers".into(),
            ));
        }
        if head.get(16..32) != Some(&SIGNATURE[..]) && !flags.has(Flags::WRONG_SIGNATURE) {
            return Err(invalid(base.saturating_add(16), "signature", 0));
        }
        let name_bytes = head.get(48..64).unwrap_or(&[]);
        let end = name_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(name_bytes.len());
        let name = String::from_utf8_lossy(name_bytes.get(..end).unwrap_or(&[])).into_owned();
        Ok(Self {
            order,
            base,
            size: u64::from(word(4)),
            flags,
            crc: word(32),
            edition: word(36),
            blocks: word(40),
            files: word(44),
            name,
        })
    }
}

/// A 12-byte inode, decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Inode {
    pub mode: u16,
    pub uid: u16,
    pub size: u32,
    pub gid: u8,
    /// The length of the name in bytes: a multiple of 4.
    pub name_len: u32,
    /// Where the inode's data or first child starts, in bytes.
    pub offset: u64,
}

impl Inode {
    pub(crate) fn parse(order: ByteOrder, b: &[u8]) -> Self {
        let mode = order.u16(b.get(0..2).unwrap_or(&[]));
        let uid = order.u16(b.get(2..4).unwrap_or(&[]));
        let w1 = order.u32(b.get(4..8).unwrap_or(&[]));
        let w2 = order.u32(b.get(8..12).unwrap_or(&[]));
        // Bit fields: the first declared sits in the low bits of a little-endian
        // word and in the high bits of a big-endian one.
        let (size, gid, name_units, offset) = match order {
            ByteOrder::Little => (w1 & 0x00ff_ffff, w1 >> 24, w2 & 0x3f, w2 >> 6),
            ByteOrder::Big => (w1 >> 8, w1 & 0xff, w2 >> 26, w2 & 0x03ff_ffff),
        };
        Self {
            mode,
            uid,
            size,
            gid: u8::try_from(gid).unwrap_or(0),
            name_len: name_units.saturating_mul(4),
            offset: u64::from(offset).saturating_mul(4),
        }
    }

    pub(crate) fn encode(&self, order: ByteOrder) -> [u8; 12] {
        let units = self.name_len / 4;
        let off = u32::try_from(self.offset / 4).unwrap_or(0);
        let (w1, w2) = match order {
            ByteOrder::Little => (
                (self.size & 0x00ff_ffff) | (u32::from(self.gid) << 24),
                (units & 0x3f) | (off << 6),
            ),
            ByteOrder::Big => (
                (self.size << 8) | u32::from(self.gid),
                ((units & 0x3f) << 26) | (off & 0x03ff_ffff),
            ),
        };
        let mut out = [0u8; 12];
        out[0..2].copy_from_slice(&order.put16(self.mode));
        out[2..4].copy_from_slice(&order.put16(self.uid));
        out[4..8].copy_from_slice(&order.put32(w1));
        out[8..12].copy_from_slice(&order.put32(w2));
        out
    }

    pub(crate) fn is_dir(&self) -> bool {
        self.mode & 0xf000 == 0x4000
    }
    pub(crate) fn is_file(&self) -> bool {
        self.mode & 0xf000 == 0x8000
    }
    pub(crate) fn is_link(&self) -> bool {
        self.mode & 0xf000 == 0xa000
    }
    /// True when the inode has block data (a file or a symbolic link).
    pub(crate) fn has_blocks(&self) -> bool {
        self.is_file() || self.is_link()
    }
}

/// CRC-32 (the zlib one) of `data`, continuing from `crc`.
pub fn crc32(crc: u32, data: &[u8]) -> u32 {
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::indexing_slicing
    )]
    const fn table() -> [u32; 256] {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    }
    static TABLE: [u32; 256] = table();
    let mut c = !crc;
    for &b in data {
        let idx = usize::from(u8::try_from((c ^ u32::from(b)) & 0xff).unwrap_or(0));
        c = TABLE.get(idx).copied().unwrap_or(0) ^ (c >> 8);
    }
    !c
}
