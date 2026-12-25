# atlas-cramfs

Read cramfs images in pure Rust, with no driver, no mounting and no `unsafe`, and encode a new one. Part of the [Disk Atlas](https://disk-atlas.julianloy.com/docs) family: the image opens as an `atlas-fs-core` `FileSystem`, so a file explorer can list and read it like any other volume.

## Quick start

```rust,no_run
use std::sync::Arc;
use atlas_fs_core::fs::{FileSystem, Stream};
use atlas_fs_core::io::file::FileSource;

let source = Arc::new(FileSource::open("rootfs.cramfs".as_ref())?);
let fs = atlas_cramfs::mount(source)?; // finds the block size
let node = fs.lookup(fs.root(), "etc")?.expect("a folder called etc");
println!("{:?}", fs.metadata(node)?.owner);
# Ok::<(), atlas_fs_core::error::Error>(())
```

## Features

| Area | Supported |
|---|---|
| Images | little and big endian, the padded form (superblock at byte 512), explicit holes (`mkfs.cramfs -z`), any block size from 512 to 65536 (the image does not record it: `mount` finds it by decompressing the first blocks of its files, `mount_with` takes it) |
| Entries | folders, files, symbolic links, devices, pipes and sockets; mode, user and group; no timestamps (the format has none) |
| Checks | every offset, length and count is validated; a folder's entries must come after the folder's own inode (no loops); `verify_crc` checks the superblock CRC-32 as `fsck.cramfs` does |
| Encoding | `build::encode` writes a tree to a seekable output, streaming each file from a `BlockSource` one block at a time; output passes `fsck.cramfs --extract` and the kernel's mount |

Not supported (reported as an unsupported-feature error): images over 256 MiB with shifted offsets, and execute-in-place direct block pointers.

Limits the encoder refuses: a file over 16 MiB, a name over 252 bytes, a user over 16 bits, a group over 8 bits, an image over 256 MiB. Linux itself mounts only images whose block size is its page size.

Licence: MIT OR Apache-2.0.

## Install

```toml
[dependencies]
atlas-cramfs = "26.2.0-a"
atlas-fs-core = "26.2.0-a"
```

Versions follow `26.MAJOR.MINOR-STAGE`: the year, the major and minor version, and a stage letter (`a` alpha, `b` beta, `s` stable). Cargo treats a stage suffix as a pre-release, so name the version exactly as above.
## Capabilities

<!-- capabilities:cramfs -->
**cramfs** (filesystem)

| Feature | Read | Write |
|---|---|---|
| Browse | generated images (`doc:tools/y5/diff-check.sh`): mkfs.cramfs images (little-endian, no big file: the format stops at 16 MiB); both byte orders and the padded form are read, not differentially checked | - |
| Read data | generated images (`doc:tools/y5/diff-check.sh`) | - |
| Compression | generated images (`doc:tools/y5/diff-check.sh`) | - |
| Symbolic links | implemented | - |
| Times, mode, owner | implemented: no timestamps: the format has none | - |
| Journal | n/a | n/a |
| Extended attributes | n/a | n/a |
| Hard links | n/a | n/a |
| Create | - | generated images (`release:SquashFS and cramfs rebuild`): the image is rebuilt whole and swapped in (Apply) |
| Rename and move | - | generated images (`release:SquashFS and cramfs rebuild`) |
| Remove | - | generated images (`release:SquashFS and cramfs rebuild`) |
| Overwrite | - | generated images (`release:SquashFS and cramfs rebuild`) |
| Crash safety | - | generated images (`release:SquashFS and cramfs rebuild`): cuts are sampled every 61st byte |
| Verify after write | - | implemented (`test:a_rebuilt_cramfs_that_reads_back_wrong_names_the_file_and_leaves_the_original`): Apply reads the rebuilt image back (every entry and every file) before it replaces the original; a copy into the pending overlay is not read back, it reads from its own source |

Limits and unsupported features:

- Images over 256 MiB with shifted offsets and execute-in-place pointers are not read; the encoder refuses a file over 16 MiB and a name over 252 bytes.
<!-- /capabilities:cramfs -->
