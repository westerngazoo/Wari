// SPDX-License-Identifier: AGPL-3.0-only
//! Embedded raw Tier-1 IPC-flood probe (`apps/ipcflood`, PM-115).
//!
//! Baked, not runtime-loaded: the probe needs an Endpoint cap, and the
//! Supervisor ceiling withholds IPC from every runtime-loaded module
//! (`runtime::modreg`). Like the hello blob it rides the kernel image
//! unsigned and inherits the image's provenance.
//!
//! Built and staged by `scripts/build.sh` step 2 (`--programs`).

/// Raw `.wasm` bytes of the IPC-flood probe. No envelope.
pub static IPCFLOOD_WASM: &[u8] = include_bytes!("../../../build/apps/ipcflood.wasm");
