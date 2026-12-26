//! Evolve Drive core: account keys, device pairing, encrypted chunks and the folder-tree CRDT.
//! Pure computation, no I/O, so it builds for native and `wasm32-unknown-unknown` alike.

pub mod crypto;
pub mod csv;
pub mod drive;
pub mod error;
pub mod files;
pub mod format;
pub mod formula;
mod formula_names;
pub mod keys;
pub mod pair;
pub mod sheet;
pub mod totp;

pub use drive::{DeviceKey, DeviceSeal, Drive, Entry, KeyringUpdate, PassShare, PasskeySlot, Registration, SlotShare};
pub use error::{Error, Result};
/// For the programs built on this crate (memory that holds a code or a key is wiped when dropped).
pub use zeroize;
pub use files::{Blob, FileEncryptor, FileReader, CHUNK};
pub use keys::{KdfParams, RequestAuth, Sealed};
pub use pair::{Approval, NewDevice, PairGrant, PairRequest, PairResponse};
