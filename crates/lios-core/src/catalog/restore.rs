use super::pack::{parse_chunk_id_v1, validate_v1_manifest, WholeFileHashingWriter};
use super::staging::is_link_or_junction;
use super::tree::{catalog_node, child_ids};
use super::*;

impl Catalog {
    pub fn restore(
        &self,
        selection: CatalogSelection,
        key: &KeyFile,
        options: RestoreOptions,
    ) -> Result<()> {
        let loaded = self.load_catalog_v1(key)?;
        fs::create_dir_all(&options.output_dir)?;
        match selection {
            CatalogSelection::All => {
                restore_node_v1(
                    &loaded.catalog,
                    &loaded.catalog.root_id,
                    &options.output_dir,
                    key,
                    &self.staging_dir,
                    &options,
                )?;
            }
            CatalogSelection::Node(id) => {
                restore_node_v1(
                    &loaded.catalog,
                    &id,
                    &options.output_dir,
                    key,
                    &self.staging_dir,
                    &options,
                )?;
            }
            CatalogSelection::Nodes(ids) => {
                for id in ids {
                    restore_node_v1(
                        &loaded.catalog,
                        &id,
                        &options.output_dir,
                        key,
                        &self.staging_dir,
                        &options,
                    )?;
                }
            }
        }
        Ok(())
    }
}

pub(super) fn restore_node_v1(
    catalog: &CatalogV1,
    node_id: &str,
    parent: &Path,
    key: &KeyFile,
    staging_dir: &Path,
    options: &RestoreOptions,
) -> Result<()> {
    let node = catalog_node(catalog, node_id)?;
    let node_name = node.descriptor.name.clone();
    let restore_root = &options.output_dir;
    match &node.descriptor.kind {
        NodeDescriptorKindV1::Directory => {
            let dir = parent.join(node_name);
            ensure_restore_descendants_safe(restore_root, &dir)?;
            fs::create_dir_all(&dir)?;
            ensure_restore_descendants_safe(restore_root, &dir)?;
            for child_id in child_ids(catalog, node_id) {
                restore_node_v1(catalog, child_id, &dir, key, staging_dir, options)?;
            }
        }
        NodeDescriptorKindV1::File {
            object_id,
            content_sha256,
            original_size,
        } => {
            let requested_path = parent.join(node_name);
            ensure_restore_descendants_safe(restore_root, &requested_path)?;
            let output_path = resolve_restore_path(&requested_path);
            ensure_restore_descendants_safe(restore_root, &output_path)?;
            if let Some(output_parent) = output_path.parent() {
                ensure_restore_descendants_safe(restore_root, output_parent)?;
                fs::create_dir_all(output_parent)?;
                ensure_restore_descendants_safe(restore_root, output_parent)?;
            }
            let object = catalog.content_objects.get(object_id).ok_or_else(|| {
                LiosError::DataCorruption(format!("missing content object: {object_id}"))
            })?;
            if object.content_sha256 != *content_sha256 || object.original_size != *original_size {
                return Err(LiosError::DataCorruption(format!(
                    "file node content metadata mismatch: {node_id}"
                )));
            }
            let mut output = SiblingTempFile::create(&output_path, ".lios-part")?;
            let mut file_hasher = Sha256::new();
            let mut restored_size = 0u64;
            let StorageRef::V1(storage) = &object.storage;
            validate_v1_manifest(object, storage, key, staging_dir)?;
            let mut chunks = storage.chunks.iter().collect::<Vec<_>>();
            chunks.sort_by_key(|chunk| chunk.index);
            for chunk in chunks {
                if chunk.format_version != 1 {
                    return Err(LiosError::Unsupported(format!(
                        "unknown chunk format version: {}",
                        chunk.format_version
                    )));
                }
                let chunk_path = staging_dir.join(&chunk.path);
                if fs::metadata(&chunk_path)?.len() != chunk.encoded_size
                    || crate::hash::sha256_file(&chunk_path)? != chunk.encoded_sha256
                {
                    return Err(LiosError::Crypto);
                }
                let chunk_id = parse_chunk_id_v1(&chunk.chunk_id)?;
                let input = fs::File::open(&chunk_path)?;
                let writer = WholeFileHashingWriter::new(output.file_mut(), &mut file_hasher);
                let stats = decode_chunk_stream_v1(
                    key,
                    chunk_id,
                    input,
                    writer,
                    &ChunkDecodeLimitsV1::for_chunk(chunk.original_size),
                )?;
                if stats.original_bytes != chunk.original_size
                    || hex::encode(stats.original_sha256) != chunk.original_sha256
                    || stats.encoded_bytes != chunk.encoded_size
                    || hex::encode(stats.encoded_sha256) != chunk.encoded_sha256
                {
                    return Err(LiosError::Crypto);
                }
                restored_size = restored_size
                    .checked_add(stats.original_bytes)
                    .filter(|size| *size <= *original_size)
                    .ok_or_else(|| {
                        LiosError::DataCorruption("restored file exceeds declared size".to_string())
                    })?;
            }
            if restored_size != *original_size
                || hex::encode(file_hasher.finalize()) != *content_sha256
            {
                return Err(LiosError::Crypto);
            }
            ensure_restore_descendants_safe(restore_root, &output_path)?;
            output.persist_new(&output_path)?;
        }
    }
    Ok(())
}

pub(super) fn ensure_restore_descendants_safe(root: &Path, path: &Path) -> Result<()> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| LiosError::InvalidRelativePath(path.to_path_buf()))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        match component {
            std::path::Component::CurDir => continue,
            std::path::Component::Normal(part) => current.push(part),
            _ => return Err(LiosError::InvalidRelativePath(path.to_path_buf())),
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) if is_link_or_junction(&current, &metadata)? => {
                return Err(LiosError::Unsupported(format!(
                    "restore path contains symlink or junction: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(super) fn resolve_restore_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("restored");
    let extension = path.extension().and_then(|e| e.to_str());
    for index in 1.. {
        let file_name = match extension {
            Some(extension) => format!("{stem} (restored {index}).{extension}"),
            None => format!("{stem} (restored {index})"),
        };
        let candidate = parent.join(file_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!()
}
