# Changelog

## 26.1.1-a

- Licence: MIT OR Apache-2.0 (was GPL-3.0-or-later). The version moves to 26.1.1-a so the new licence is on crates.io; earlier releases keep theirs.

## 26.1.0-a

First release: cramfs of Disk Atlas as its own crate.

- Reads both byte orders, padded images, explicit holes and any block size (found from the data).
- `verify_crc`, and an encoder (`build::encode`) whose output passes `fsck.cramfs` and the kernel mount.
