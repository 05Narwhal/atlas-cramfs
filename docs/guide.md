## Image variants

A cramfs image is a 64-byte superblock, 12-byte inodes with their names, and file data in zlib-compressed blocks. Images differ in a few ways, and this crate handles each:

| Variant | What it is | Read | Encode |
|---|---|---|---|
| Little endian | what `mkfs.cramfs` writes on x86 and ARM | yes | yes |
| Big endian | `mkfs.cramfs -N big` | yes | yes |
| Padded | 512 bytes of padding, then the superblock | yes | yes |
| Explicit holes | blocks of zeros stored with no data | yes | yes |
| Block size 512 to 65536 | any power of two | yes | yes |
| Shifted offsets | images over 256 MiB | no | no |
| Direct block pointers | execute in place | no | no |

The image does not record its block size. Linux mounts only images whose block size is its page size.

The format has no timestamps, no extended attributes and no hard links.

## Opening an image

[`mount`] reads the superblock at byte 0 or 512 and finds the block size. The source is the image itself.

```rust,no_run
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::io::file::FileSource;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let source = Arc::new(FileSource::open(Path::new("rootfs.cramfs"))?);
let image = atlas_cramfs::mount(source)?;
println!(
    "{:?}: {} byte blocks, {:?}, checksum ok: {}",
    image.name(),
    image.block_size(),
    image.byte_order(),
    image.verify_crc()?,
);
# Ok(())
# }
```

To find the block size, [`mount`] decompresses the first blocks of some files with each size in turn, 4096 first. If you know the size, give it to [`mount_with`]:

```rust,no_run
# use std::sync::Arc;
# use atlas_fs_core::io::file::FileSource;
# fn main() -> Result<(), atlas_fs_core::error::Error> {
# let source = Arc::new(FileSource::open("rootfs.cramfs".as_ref())?);
let options = atlas_cramfs::MountOptions {
    block_size: Some(8192),
};
let image = atlas_cramfs::mount_with(source, options)?;
# Ok(())
# }
```

Mounting fails for a source without the cramfs magic number, an image longer than its source, and an image with shifted offsets or direct block pointers. It does not check the checksum: call `verify_crc` for that. `fsid` gives the checksum, edition, block count and file count the superblock records.

## Reading files and folders

[`Cramfs`] implements [`FileSystem`](atlas_fs_core::fs::FileSystem), so folders, content and metadata are read as on any other `atlas-*` volume.

```rust,no_run
use atlas_fs_core::error::Result;
use atlas_fs_core::fs::{FileSystem, Stream};
use atlas_fs_core::io::block::BlockSource;

fn read_file(image: &atlas_cramfs::Cramfs, folder: &str, name: &str) -> Result<Option<Vec<u8>>> {
    let Some(dir) = image.lookup(image.root(), folder)? else {
        return Ok(None);
    };
    let Some(node) = image.lookup(dir, name)? else {
        return Ok(None);
    };
    let content = image.open(node, Stream::Data)?;
    let mut bytes = vec![0; content.len() as usize];
    content.read_at(0, &mut bytes)?;
    Ok(Some(bytes))
}
```

- **Names** are case-sensitive. Bytes that are not UTF-8 are replaced.
- **Metadata** has the mode, user and group. There are no dates.
- **Symbolic links** report their target, and their content is the target.
- **Devices, pipes and sockets** appear as [`NodeKind::Other`](atlas_fs_core::fs::NodeKind::Other) and have no content. Their reported size is the device number.
- **Holes** read as zeros.

## Building a new image

A cramfs image cannot be changed in place. To change one, take its tree, edit it and encode a new image.

1. [`Cramfs::tree`] returns the whole tree as a [`build::Node`]. File data stays in the source.
2. Change the tree. A new file's data is [`build::Data::Bytes`] or [`build::Data::Source`].
3. [`build::encode`] writes the image to an empty, seekable output, one block of a file at a time.

```rust,no_run
use std::fs::OpenOptions;
use std::path::Path;
use std::sync::Arc;

use atlas_cramfs::build::{self, Content, Data, Node, Options};
use atlas_cramfs::Flags;
use atlas_fs_core::io::file::FileSource;

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let source = Arc::new(FileSource::open(Path::new("rootfs.cramfs"))?);
let image = atlas_cramfs::mount(source)?;

let mut root = image.tree()?;
if let Content::Dir(children) = &mut root.content {
    children.retain(|node| node.name != "tmp");
    let text: Arc<[u8]> = Arc::from(&b"hello\n"[..]);
    children.push(Node::file("motd", 0o644, Data::Bytes(text)));
}

// Keep the settings of the image it came from.
let options = Options {
    order: image.byte_order(),
    block_size: image.block_size(),
    holes: image.flags().has(Flags::HOLES),
    padded: image.base() == 512,
    name: image.name().to_owned(),
    edition: image.fsid().1,
};
let mut out = OpenOptions::new()
    .read(true)
    .write(true)
    .create_new(true)
    .open("new.cramfs")?;
build::encode(&root, &options, &mut out)?;

// Read the new image back and compare every entry and every file.
let written = atlas_cramfs::mount(Arc::new(FileSource::open(Path::new("new.cramfs"))?))?;
build::verify_written(&root, &written.tree()?)?;
# Ok(())
# }
```

Write to a new file, never over the source: file data is read from the source while the image is written. Blocks of files kept from the source are copied as stored when the block size is the same, so they are not compressed again.

The encoder refuses what the format cannot hold:

| Limit | Value |
|---|---|
| File size | under 16 MiB ([`MAX_FILE_SIZE`]) |
| Image size | 256 MiB ([`MAX_IMAGE_SIZE`]) |
| Name | 252 bytes ([`MAX_NAME_LEN`]) |
| Volume name | 15 bytes |
| User ID | 16 bits |
| Group ID | 8 bits |

## Safety and limits

- No `unsafe`. The crate forbids it.
- Every offset, length and count read from the image is checked before use. Damage is an error, never a panic.
- A folder's entries must come after the folder's own inode, so reading cannot loop. `tree` also stops at 4,194,304 entries, 64 MiB of names and link targets, and 256 levels of folders.
- Encoded images are tested with `fsck.cramfs` and the Linux kernel. Reading is compared with what those two show for `mkfs.cramfs` images.

[`CAPABILITIES`] is the same information as data: each feature, read and write, and how it is known.
