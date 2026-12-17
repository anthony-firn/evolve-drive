//! Evolve Drive MCP server: a local program that becomes one of your paired devices and offers your
//! files and spreadsheets to an AI assistant over the Model Context Protocol (JSON-RPC on stdio).
//!
//! The drive is end-to-end encrypted, so this cannot be a hosted service: the keys live on this device.
//! Everything here reuses `evolve-drive-core` (crypto, pairing, tree, sheets) and the node's blocking
//! client (sync). Limits such as `--read-only` and `--root` are enforced by this program only.

pub mod a1;
pub mod pairing;
pub mod paths;
pub mod rpc;
pub mod session;
pub mod state;
pub mod tools;
