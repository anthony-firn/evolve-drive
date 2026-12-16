//! Evolve Drive storage node.
//!
//! The node stores, per account: the sealed keyring, the public keys of the account and its devices,
//! opaque blobs (chunks and manifests, named by the BLAKE3 hash of their ciphertext) and an ordered
//! log of encrypted CRDT updates. It never receives a key that opens any of them. Every request except
//! the first steps of pairing and recovery is signed by a registered device.

pub mod client;
pub mod server;
pub mod store;

pub use server::{spawn, Config, NodeHandle, CSP};
