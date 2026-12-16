//! Content-addressed encrypted chunks and the per-file manifest.
//!
//! A file is cut into 256 KiB chunks. Each chunk is padded (the last one only), encrypted with the
//! file's random key and stored under the BLAKE3 hash of its ciphertext. The manifest lists the
//! chunk ids and holds the file key; it is encrypted with a subkey of the drive key.

use crate::crypto::{blake3_hex, open, pad_prefixed, seal, unpad_prefixed};
use crate::error::{err, Error, Result};
use crate::keys::Keyring;
use serde::{Deserialize, Serialize};

pub const CHUNK: usize = 256 * 1024;
const MIN_CHUNK_BUCKET: usize = 4096;

/// An opaque object for the node: `id` is the BLAKE3 hash (hex) of `data`.
#[derive(Clone, Debug)]
pub struct Blob {
    pub id: String,
    pub data: Vec<u8>,
}

impl Blob {
    pub fn new(data: Vec<u8>) -> Blob {
        Blob { id: blake3_hex(&data), data }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub v: u32,
    pub file_id: String,
    pub size: u64,
    pub chunk_size: u32,
    pub file_key: String,
    pub chunks: Vec<String>,
}

fn chunk_aad(file_id: &str, index: u32) -> Vec<u8> {
    let mut a = format!("evolve-drive/v1/chunk\n{file_id}\n").into_bytes();
    a.extend_from_slice(&index.to_le_bytes());
    a
}

fn manifest_aad(account_id: &str) -> Vec<u8> {
    format!("evolve-drive/v1/manifest\n{account_id}").into_bytes()
}

fn chunk_bucket(n: usize) -> usize {
    if n >= CHUNK {
        CHUNK
    } else {
        n.max(MIN_CHUNK_BUCKET).next_power_of_two()
    }
}

/// Feeds chunks one at a time so the browser never holds more than one chunk of ciphertext.
pub struct FileEncryptor {
    file_id: String,
    key: [u8; 32],
    chunks: Vec<String>,
    size: u64,
    finished: bool,
}

impl Default for FileEncryptor {
    fn default() -> Self {
        Self::new()
    }
}

impl FileEncryptor {
    pub fn new() -> Self {
        FileEncryptor {
            file_id: hex::encode(crate::crypto::random::<16>()),
            key: crate::crypto::random(),
            chunks: vec![],
            size: 0,
            finished: false,
        }
    }

    /// Every chunk but the last must be exactly `CHUNK` bytes.
    pub fn push(&mut self, data: &[u8]) -> Result<Blob> {
        if self.finished || data.is_empty() || data.len() > CHUNK {
            return err("bad chunk");
        }
        if data.len() < CHUNK {
            self.finished = true;
        }
        let mut padded = data.to_vec();
        padded.resize(chunk_bucket(data.len()), 0);
        let blob = Blob::new(seal(&self.key, &chunk_aad(&self.file_id, self.chunks.len() as u32), &padded));
        self.chunks.push(blob.id.clone());
        self.size += data.len() as u64;
        Ok(blob)
    }

    pub fn finish(self, keyring: &Keyring) -> Result<(Blob, Manifest)> {
        let m = Manifest {
            v: 1,
            file_id: self.file_id,
            size: self.size,
            chunk_size: CHUNK as u32,
            file_key: hex::encode(self.key),
            chunks: self.chunks,
        };
        let plain = pad_prefixed(&serde_json::to_vec(&m)?);
        let ct = seal(&keyring.subkey("manifest"), &manifest_aad(&keyring.account_id()), &plain);
        Ok((Blob::new(ct), m))
    }
}

/// Encrypts a whole in-memory file.
pub fn encrypt_file(keyring: &Keyring, bytes: &[u8]) -> Result<(Vec<Blob>, Blob, Manifest)> {
    let mut enc = FileEncryptor::new();
    let mut blobs = Vec::new();
    for c in bytes.chunks(CHUNK) {
        blobs.push(enc.push(c)?);
    }
    let (mb, m) = enc.finish(keyring)?;
    Ok((blobs, mb, m))
}

pub struct FileReader {
    pub manifest: Manifest,
    key: [u8; 32],
}

impl FileReader {
    /// `expected_id` is the manifest id from the folder tree; the ciphertext must hash to it.
    pub fn open(keyring: &Keyring, expected_id: &str, manifest_ct: &[u8]) -> Result<FileReader> {
        if blake3_hex(manifest_ct) != expected_id {
            return err("manifest does not match its id");
        }
        let plain = open(&keyring.subkey("manifest"), &manifest_aad(&keyring.account_id()), manifest_ct)?;
        let manifest: Manifest = serde_json::from_slice(&unpad_prefixed(&plain)?)?;
        let key: [u8; 32] = hex::decode(&manifest.file_key).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| Error("bad file key".into()))?;
        if manifest.chunk_size as usize != CHUNK || manifest.chunks.len() as u64 != manifest.size.div_ceil(CHUNK as u64) {
            return err("inconsistent manifest");
        }
        Ok(FileReader { manifest, key })
    }

    pub fn decrypt_chunk(&self, index: usize, ct: &[u8]) -> Result<Vec<u8>> {
        let id = self.manifest.chunks.get(index).ok_or_else(|| Error("chunk index out of range".into()))?;
        if &blake3_hex(ct) != id {
            return err("chunk does not match its id");
        }
        let mut plain = open(&self.key, &chunk_aad(&self.manifest.file_id, index as u32), ct)?;
        let want = (self.manifest.size - (index as u64) * CHUNK as u64).min(CHUNK as u64) as usize;
        if plain.len() < want || plain[want..].iter().any(|b| *b != 0) {
            return err("bad chunk padding");
        }
        plain.truncate(want);
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_sizes_and_padding() {
        let kr = Keyring::generate();
        for n in [0usize, 1, 5000, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK + 777] {
            let data: Vec<u8> = (0..n).map(|i| (i * 31 % 251) as u8).collect();
            let (blobs, mb, m) = encrypt_file(&kr, &data).unwrap();
            assert_eq!(blobs.len(), n.div_ceil(CHUNK));
            let r = FileReader::open(&kr, &mb.id, &mb.data).unwrap();
            assert_eq!(r.manifest.file_id, m.file_id);
            let mut out = Vec::new();
            for (i, b) in blobs.iter().enumerate() {
                assert!(b.data.len() <= CHUNK + 40);
                out.extend(r.decrypt_chunk(i, &b.data).unwrap());
            }
            assert_eq!(out, data);
        }
        // Small files hide their exact size.
        let (a, ..) = encrypt_file(&kr, &[1u8; 5000]).unwrap();
        let (b, ..) = encrypt_file(&kr, &[1u8; 8000]).unwrap();
        assert_eq!(a[0].data.len(), b[0].data.len());
    }

    #[test]
    fn tamper_and_swap_are_detected() {
        let kr = Keyring::generate();
        let data = vec![9u8; CHUNK + 10];
        let (blobs, mb, _) = encrypt_file(&kr, &data).unwrap();
        let r = FileReader::open(&kr, &mb.id, &mb.data).unwrap();
        let mut bad = blobs[0].data.clone();
        bad[100] ^= 1;
        assert!(r.decrypt_chunk(0, &bad).is_err(), "hash mismatch");
        assert!(r.decrypt_chunk(1, &blobs[0].data).is_err(), "swapped chunk");
        let mut badm = mb.data.clone();
        badm[50] ^= 1;
        assert!(FileReader::open(&kr, &mb.id, &badm).is_err());
        assert!(FileReader::open(&Keyring::generate(), &mb.id, &mb.data).is_err(), "wrong key");
        assert!(FileReader::open(&kr, &"0".repeat(64), &mb.data).is_err(), "wrong id");
    }
}
