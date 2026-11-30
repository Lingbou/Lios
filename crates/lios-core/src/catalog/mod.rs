mod names;
mod pack;
mod rebuild;
mod restore;
pub mod schema;
mod staging;
mod tree;
mod verify;
pub use schema::*;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use chrono::Utc;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::atomic::{write_atomic, write_atomic_immutable, write_atomic_new, SiblingTempFile};
use crate::crypto::KeyFile;
use crate::format_v1::{
    decrypt_envelope_v1, encrypt_envelope_v1, envelope_encoded_len_v1, EnvelopeKindV1,
};
use crate::framed_v1::{
    decode_chunk_stream_v1, encode_chunk_stream_with_compression_and_whole_hasher_v1,
    ChunkDecodeLimitsV1, ChunkIdV1,
};
use crate::storage::StorageObject;
use crate::{LiosError, Result};

use names::normalize_name;
use staging::read_verified_encrypted_file;
use tree::tree_node_v1;
use verify::{prepare_catalog_for_v1_write, validate_catalog_v1};

pub const CATALOG_FILE: &str = "catalog.enc";
const FILES_DIR: &str = "objects/files";
const FILE_CHUNKS_DIR: &str = "chunks";
const FILE_MANIFEST: &str = "manifest.enc";
const NODE_DESCRIPTORS_DIR: &str = "recovery/nodes";
/// Recursive catalog consumers only run after validation. Capping the tree at
/// 256 parent-child edges keeps their stack usage conservative and predictable.
const MAX_CATALOG_DEPTH: usize = 256;

#[derive(Clone, Debug)]
pub enum CatalogSelection {
    All,
    Node(String),
    Nodes(Vec<String>),
}

#[derive(Clone, Debug)]
pub struct Catalog {
    encrypted_catalog_path: PathBuf,
    staging_dir: PathBuf,
}

impl Catalog {
    pub fn from_staging(staging_dir: impl Into<PathBuf>) -> Self {
        let staging_dir = staging_dir.into();
        Self {
            encrypted_catalog_path: staging_dir.join(CATALOG_FILE),
            staging_dir,
        }
    }

    pub fn initialize_empty(
        name: impl Into<String>,
        key: &KeyFile,
        staging_dir: impl Into<PathBuf>,
    ) -> Result<Self> {
        let staging_dir = staging_dir.into();
        fs::create_dir_all(&staging_dir)?;
        let catalog = Self::from_staging(staging_dir);
        let name = normalize_name(&name.into())?;
        let root_id = random_id();
        let descriptor = NodeDescriptorV1 {
            version: 1,
            node_id: root_id.clone(),
            parent_id: None,
            name,
            updated_at: timestamp(),
            kind: NodeDescriptorKindV1::Directory,
        };
        let mut plain = CatalogV1 {
            version: 1,
            root_id: root_id.clone(),
            nodes: BTreeMap::from([(
                root_id,
                CatalogNodeV1 {
                    descriptor,
                    descriptor_encrypted_sha256: None,
                },
            )]),
            content_index: BTreeMap::new(),
            content_objects: BTreeMap::new(),
        };
        catalog.save_v1(&mut plain, key)?;
        Ok(catalog)
    }

    pub fn encrypted_catalog_path(&self) -> &Path {
        &self.encrypted_catalog_path
    }

    pub fn decrypt_tree(&self, key: &KeyFile) -> Result<CatalogTreeNode> {
        let catalog = self.load_catalog_v1(key)?;
        tree_node_v1(&catalog.catalog, &catalog.catalog.root_id)
    }

    fn load_catalog_v1(&self, key: &KeyFile) -> Result<LoadedCatalogV1> {
        let encrypted = read_verified_encrypted_file(&self.staging_dir, CATALOG_FILE, None, None)?;
        let decrypted = decrypt_envelope_v1(key, EnvelopeKindV1::Catalog, &encrypted)?;
        let catalog: CatalogV1 = serde_json::from_slice(&decrypted)?;
        validate_catalog_v1(&catalog, true)?;
        Ok(LoadedCatalogV1 { catalog })
    }

    fn save_v1(&self, catalog: &mut CatalogV1, key: &KeyFile) -> Result<()> {
        validate_catalog_v1(catalog, true)?;
        fs::create_dir_all(self.staging_dir.join(NODE_DESCRIPTORS_DIR))?;
        for node in catalog.nodes.values_mut() {
            if node.descriptor_encrypted_sha256.is_some() {
                continue;
            }
            let plaintext = serde_json::to_vec(&node.descriptor)?;
            let encrypted = encrypt_envelope_v1(key, EnvelopeKindV1::NodeDescriptor, &plaintext)?;
            let path = self
                .staging_dir
                .join(NODE_DESCRIPTORS_DIR)
                .join(format!("{}.enc", node.descriptor.node_id));
            write_atomic(&path, &encrypted)?;
            node.descriptor_encrypted_sha256 = Some(sha256_hex(&encrypted));
        }
        let serialized = serde_json::to_vec(catalog)?;
        let encrypted = encrypt_envelope_v1(key, EnvelopeKindV1::Catalog, &serialized)?;
        write_atomic(&self.encrypted_catalog_path, &encrypted)?;
        Ok(())
    }
}

fn file_name(path: &Path) -> Result<String> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .ok_or_else(|| LiosError::MissingFileName(path.to_path_buf()))?;
    normalize_name(&name)
}

fn random_id() -> String {
    Uuid::new_v4().simple().to_string()
}

fn timestamp() -> String {
    Utc::now().to_rfc3339()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn is_precompressed_path(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "zip"
                | "gz"
                | "tgz"
                | "tar"
                | "xz"
                | "7z"
                | "bz2"
                | "zst"
                | "lz4"
                | "mp4"
                | "mkv"
                | "mov"
                | "avi"
                | "webm"
                | "flv"
                | "wmv"
                | "mp3"
                | "flac"
                | "aac"
                | "ogg"
                | "m4a"
                | "wav"
                | "jpg"
                | "jpeg"
                | "png"
                | "webp"
                | "gif"
                | "heic"
                | "avif"
                | "iso"
                | "dmg"
                | "apk"
                | "ipa"
                | "whl"
                | "jar"
                | "war"
                | "pdf"
                | "docx"
                | "xlsx"
                | "pptx"
        )
    } else {
        false
    }
}

#[cfg(test)]
mod tests;
