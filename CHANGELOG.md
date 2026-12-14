# Changelog

## 26.1.1-a

- Licence: MIT OR Apache-2.0 (26.1.0-a was published under GPL-3.0-or-later and stays under it, and is yanked). The version moves to 26.1.1-a so the new licence is on crates.io.

## 26.1.0-a

First release: cramfs of Disk Atlas as its own crate.

- Reads both byte orders, padded images, explicit holes and any block size (found from the data).
- `verify_crc`, and an encoder (`build::encode`) whose output passes `fsck.cramfs` and the kernel mount.
