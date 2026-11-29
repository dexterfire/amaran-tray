//! Shared library for the tray and the bridge.
//!
//! `mesh` is the Bluetooth Mesh access-layer codec used by `amaran-bridge`,
//! `protocol` is the vendor wire format shared with the tray, and `bridge` is
//! the pure request/response layer of the bridge. None of them do I/O here.

pub mod bridge;
pub mod mesh;
pub mod provision;
pub mod protocol;
