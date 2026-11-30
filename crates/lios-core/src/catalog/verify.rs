use super::names::{validate_remote_object_path, windows_name_key};
use super::pack::{
    expected_v1_manifest, parse_chunk_id_v1, validate_v1_manifest_bytes, WholeFileHashingWriter,
};
use super::staging::{open_verified_staging_file, read_verified_encrypted_file};
use super::tree::{
    catalog_node, collect_content_remote_files, collect_descendant_ids, is_managed_integrity_path,
    rebuild_content_index,
};
use super::*;

impl Catalog {
    pub fn remote_files_for_selection(
        &self,
        selection: &CatalogSelection,
        key: &KeyFile,
    ) -> Result<Vec<CatalogRemoteFile>> {
        let loaded = self.load_catalog_v1(key)?;
        let selected_ids = match selection {
            CatalogSelection::All => vec![loaded.catalog.root_id.clone()],
            CatalogSelection::Node(id) => {
                catalog_node(&loaded.catalog, id)?;
                vec![id.clone()]
            }
            CatalogSelection::Nodes(ids) => {
                for id in ids {
                    catalog_node(&loaded.catalog, id)?;
                }
                ids.clone()
            }
        };
        let mut files = Vec::new();
        let mut object_ids = HashSet::new();
        let mut node_ids = HashSet::new();
        for id in selected_ids {
            collect_descendant_ids(&loaded.catalog, &id, &mut node_ids);
        }
        for (id, node) in &loaded.catalog.nodes {
            let sha256 = node.descriptor_encrypted_sha256.as_ref().ok_or_else(|| {
                LiosError::DataCorruption(format!(
                    "native v1 node descriptor hash is missing: {id}"
                ))
            })?;
            let expected_size =
                envelope_encoded_len_v1(serde_json::to_vec(&node.descriptor)?.len())?;
            files.push(CatalogRemoteFile {
                path: format!("{NODE_DESCRIPTORS_DIR}/{id}.enc"),
                expected_size: Some(expected_size),
                sha256: Some(sha256.clone()),
            });
        }
        for id in &node_ids {
            let node = catalog_node(&loaded.catalog, id)?;
            if let NodeDescriptorKindV1::File { object_id, .. } = &node.descriptor.kind {
                object_ids.insert(object_id.clone());
            }
        }
        for object_id in object_ids {
            let object = loaded
                .catalog
                .content_objects
                .get(&object_id)
                .ok_or_else(|| {
                    LiosError::DataCorruption(format!("missing content object: {object_id}"))
                })?;
            collect_content_remote_files(object, &mut files)?;
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files.dedup_by(|a, b| a.path == b.path);
        Ok(files)
    }

    pub fn verify_remote_inventory(
        &self,
        key: &KeyFile,
        remote_objects: &[StorageObject],
    ) -> Result<CatalogRemoteIntegrityReport> {
        let mut expected = self.remote_files_for_selection(&CatalogSelection::All, key)?;
        let catalog_bytes =
            read_verified_encrypted_file(&self.staging_dir, CATALOG_FILE, None, None)?;
        expected.push(CatalogRemoteFile {
            path: CATALOG_FILE.to_string(),
            expected_size: Some(
                u64::try_from(catalog_bytes.len()).map_err(|_| {
                    LiosError::DataCorruption("catalog size overflowed".to_string())
                })?,
            ),
            sha256: Some(sha256_hex(&catalog_bytes)),
        });

        let mut expected_paths = HashSet::with_capacity(expected.len());
        for file in &expected {
            if !expected_paths.insert(file.path.as_str()) {
                return Err(LiosError::DataCorruption(format!(
                    "duplicate expected remote object: {}",
                    file.path
                )));
            }
        }
        let mut remote_by_path = HashMap::with_capacity(remote_objects.len());
        let mut remote_windows_paths = HashSet::with_capacity(remote_objects.len());
        for object in remote_objects {
            if !remote_windows_paths.insert(windows_name_key(&object.path))
                || remote_by_path
                    .insert(object.path.as_str(), object)
                    .is_some()
            {
                return Err(LiosError::DataCorruption(format!(
                    "duplicate remote object path: {}",
                    object.path
                )));
            }
        }

        let mut report = CatalogRemoteIntegrityReport {
            expected_objects: u64::try_from(expected.len()).map_err(|_| {
                LiosError::DataCorruption("expected remote object count overflowed".to_string())
            })?,
            ..CatalogRemoteIntegrityReport::default()
        };
        for file in &expected {
            let remote = remote_by_path.get(file.path.as_str()).ok_or_else(|| {
                LiosError::DataCorruption(format!(
                    "referenced remote object is missing: {}",
                    file.path
                ))
            })?;
            if file
                .expected_size
                .is_some_and(|expected_size| remote.size != expected_size)
            {
                return Err(LiosError::DataCorruption(format!(
                    "remote object size mismatch: {}",
                    file.path
                )));
            }
            if file
                .sha256
                .as_deref()
                .is_some_and(|expected_sha256| remote.sha256.as_deref() != Some(expected_sha256))
            {
                return Err(LiosError::DataCorruption(format!(
                    "remote object LFS OID mismatch: {}",
                    file.path
                )));
            }
            if file.expected_size.is_some() && file.sha256.is_some() {
                report.verified_objects =
                    report.verified_objects.checked_add(1).ok_or_else(|| {
                        LiosError::DataCorruption(
                            "verified remote object count overflowed".to_string(),
                        )
                    })?;
            } else {
                report.metadata_limited_objects = report
                    .metadata_limited_objects
                    .checked_add(1)
                    .ok_or_else(|| {
                        LiosError::DataCorruption(
                            "metadata-limited object count overflowed".to_string(),
                        )
                    })?;
            }
            report.encoded_bytes_verified = report
                .encoded_bytes_verified
                .checked_add(remote.size)
                .ok_or_else(|| {
                    LiosError::DataCorruption("verified remote byte count overflowed".to_string())
                })?;
        }
        report.unreferenced_managed_objects = u64::try_from(
            remote_objects
                .iter()
                .filter(|object| {
                    is_managed_integrity_path(&object.path)
                        && !expected_paths.contains(object.path.as_str())
                })
                .count(),
        )
        .map_err(|_| {
            LiosError::DataCorruption("unreferenced remote object count overflowed".to_string())
        })?;
        Ok(report)
    }

    pub fn verify_staged_integrity(&self, key: &KeyFile) -> Result<CatalogIntegrityReport> {
        let loaded = self.load_catalog_v1(key)?;
        let mut report = CatalogIntegrityReport::default();
        for (node_id, node) in &loaded.catalog.nodes {
            let expected_sha256 = node.descriptor_encrypted_sha256.as_ref().ok_or_else(|| {
                LiosError::DataCorruption(format!(
                    "native v1 node descriptor hash is missing: {node_id}"
                ))
            })?;
            let relative_path = format!("{NODE_DESCRIPTORS_DIR}/{node_id}.enc");
            let encrypted = read_verified_encrypted_file(
                &self.staging_dir,
                &relative_path,
                Some(expected_sha256),
                None,
            )?;
            let plaintext = decrypt_envelope_v1(key, EnvelopeKindV1::NodeDescriptor, &encrypted)?;
            let descriptor: NodeDescriptorV1 = serde_json::from_slice(&plaintext)?;
            if descriptor != node.descriptor {
                return Err(LiosError::DataCorruption(format!(
                    "node descriptor mismatch: {node_id}"
                )));
            }
            report.nodes_verified = report.nodes_verified.checked_add(1).ok_or_else(|| {
                LiosError::DataCorruption("verified node count overflowed".to_string())
            })?;
            add_verified_encoded_bytes(&mut report, encrypted.len())?;
        }

        for object in loaded.catalog.content_objects.values() {
            verify_content_object_integrity(object, key, &self.staging_dir, &mut report)?;
            report.objects_verified = report.objects_verified.checked_add(1).ok_or_else(|| {
                LiosError::DataCorruption("verified object count overflowed".to_string())
            })?;
            report.original_bytes_verified = report
                .original_bytes_verified
                .checked_add(object.original_size)
                .ok_or_else(|| {
                    LiosError::DataCorruption("verified original byte count overflowed".to_string())
                })?;
        }
        Ok(report)
    }
}

pub(super) fn validate_catalog_v1(
    catalog: &CatalogV1,
    require_canonical_node_ids: bool,
) -> Result<()> {
    if catalog.version != 1 {
        return Err(LiosError::Unsupported(format!(
            "unknown catalog version: {}",
            catalog.version
        )));
    }
    if require_canonical_node_ids {
        validate_opaque_id_v1(&catalog.root_id, "node")?;
    }
    let root = catalog
        .nodes
        .get(&catalog.root_id)
        .ok_or_else(|| LiosError::DataCorruption("catalog root node is missing".to_string()))?;
    if root.descriptor.parent_id.is_some() {
        return Err(LiosError::DataCorruption(
            "catalog root has a parent".to_string(),
        ));
    }
    let mut children_by_parent = HashMap::<&str, Vec<&str>>::new();
    let mut sibling_names = HashMap::<&str, HashSet<String>>::new();
    for (id, node) in &catalog.nodes {
        if require_canonical_node_ids {
            validate_opaque_id_v1(id, "node")?;
        }
        if node.descriptor.version != 1 || node.descriptor.node_id != *id {
            return Err(LiosError::DataCorruption(format!(
                "invalid catalog node descriptor: {id}"
            )));
        }
        if id != &catalog.root_id {
            let parent_id = node.descriptor.parent_id.as_deref().ok_or_else(|| {
                LiosError::DataCorruption(format!("non-root catalog node has no parent: {id}"))
            })?;
            let parent = catalog.nodes.get(parent_id).ok_or_else(|| {
                LiosError::DataCorruption(format!("missing catalog parent: {parent_id}"))
            })?;
            if !matches!(parent.descriptor.kind, NodeDescriptorKindV1::Directory) {
                return Err(LiosError::DataCorruption(format!(
                    "catalog parent is not a directory: {parent_id}"
                )));
            }
            let name_key = windows_name_key(&node.descriptor.name);
            if !sibling_names.entry(parent_id).or_default().insert(name_key) {
                return Err(LiosError::DataCorruption(format!(
                    "duplicate sibling name under Windows semantics: {}",
                    node.descriptor.name
                )));
            }
            children_by_parent
                .entry(parent_id)
                .or_default()
                .push(id.as_str());
        }
        if let NodeDescriptorKindV1::File {
            object_id,
            content_sha256,
            original_size,
        } = &node.descriptor.kind
        {
            let object = catalog.content_objects.get(object_id).ok_or_else(|| {
                LiosError::DataCorruption(format!("missing content object: {object_id}"))
            })?;
            if object.content_sha256 != *content_sha256 || object.original_size != *original_size {
                return Err(LiosError::DataCorruption(format!(
                    "file node content metadata mismatch: {id}"
                )));
            }
        }
    }
    let mut visited = HashSet::with_capacity(catalog.nodes.len());
    let mut pending = vec![(catalog.root_id.as_str(), 0usize)];
    while let Some((node_id, depth)) = pending.pop() {
        if depth > MAX_CATALOG_DEPTH {
            return Err(catalog_depth_error());
        }
        if !visited.insert(node_id) {
            return Err(LiosError::DataCorruption(format!(
                "catalog node is reachable more than once: {node_id}"
            )));
        }
        if let Some(children) = children_by_parent.get(node_id) {
            let child_depth = depth.checked_add(1).ok_or_else(catalog_depth_error)?;
            if child_depth > MAX_CATALOG_DEPTH {
                return Err(catalog_depth_error());
            }
            pending.extend(children.iter().map(|child_id| (*child_id, child_depth)));
        }
    }
    if visited.len() != catalog.nodes.len() {
        return Err(LiosError::DataCorruption(
            "catalog contains a cycle or disconnected node".to_string(),
        ));
    }
    let mut remote_paths = HashSet::new();
    for (object_id, object) in &catalog.content_objects {
        if object.object_id != *object_id {
            return Err(LiosError::DataCorruption(format!(
                "content object id mismatch: {object_id}"
            )));
        }
        validate_storage_ref(object, &mut remote_paths)?;
    }
    for (sha256, object_id) in &catalog.content_index {
        let object = catalog.content_objects.get(object_id).ok_or_else(|| {
            LiosError::DataCorruption(format!("content index object is missing: {object_id}"))
        })?;
        if object.content_sha256 != *sha256 {
            return Err(LiosError::DataCorruption(format!(
                "content index hash mismatch: {sha256}"
            )));
        }
    }
    for object in catalog.content_objects.values() {
        if !catalog.content_index.contains_key(&object.content_sha256) {
            return Err(LiosError::DataCorruption(format!(
                "content index hash is missing: {}",
                object.content_sha256
            )));
        }
    }
    Ok(())
}

pub(super) fn catalog_depth_error() -> LiosError {
    LiosError::DataCorruption(format!(
        "catalog depth exceeds conservative limit of {MAX_CATALOG_DEPTH}"
    ))
}

pub(super) fn validate_storage_ref(
    object: &ContentObject,
    remote_paths: &mut HashSet<String>,
) -> Result<()> {
    let StorageRef::V1(storage) = &object.storage;
    validate_opaque_id_v1(&object.object_id, "object")?;
    let expected_manifest = format!("{FILES_DIR}/{}/{}", object.object_id, FILE_MANIFEST);
    if storage.manifest_path != expected_manifest {
        return Err(LiosError::DataCorruption(format!(
            "invalid v1 manifest path: {}",
            storage.manifest_path
        )));
    }
    validate_remote_object_path(&storage.manifest_path)?;
    if !remote_paths.insert(windows_name_key(&storage.manifest_path)) {
        return Err(LiosError::DataCorruption(format!(
            "duplicate v1 object path: {}",
            storage.manifest_path
        )));
    }
    for (index, chunk) in storage.chunks.iter().enumerate() {
        validate_remote_object_path(&chunk.path)?;
        if !remote_paths.insert(windows_name_key(&chunk.path)) {
            return Err(LiosError::DataCorruption(format!(
                "duplicate v1 object path: {}",
                chunk.path
            )));
        }
        if chunk.index != index || chunk.format_version != 1 {
            return Err(LiosError::DataCorruption(format!(
                "invalid v1 chunk reference: {}",
                chunk.path
            )));
        }
        validate_lower_hex_id(&chunk.chunk_id, 64, "chunk")?;
        parse_chunk_id_v1(&chunk.chunk_id)?;
        let expected_path = format!(
            "{FILES_DIR}/{}/{FILE_CHUNKS_DIR}/{}.lios",
            object.object_id, chunk.chunk_id
        );
        if chunk.path != expected_path {
            return Err(LiosError::DataCorruption(format!(
                "invalid v1 chunk path: {}",
                chunk.path
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_opaque_id_v1(value: &str, kind: &'static str) -> Result<()> {
    validate_lower_hex_id(value, 32, kind)
}

pub(super) fn validate_lower_hex_id(
    value: &str,
    expected_len: usize,
    kind: &'static str,
) -> Result<()> {
    if value.len() != expected_len
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(LiosError::DataCorruption(format!(
            "invalid v1 {kind} id: {value}"
        )));
    }
    Ok(())
}

pub(super) fn prepare_catalog_for_v1_write(loaded: &mut LoadedCatalogV1) -> Result<()> {
    loaded.catalog.version = 1;
    rebuild_content_index(&mut loaded.catalog);
    validate_catalog_v1(&loaded.catalog, true)
}

pub(super) fn add_verified_encoded_bytes(
    report: &mut CatalogIntegrityReport,
    encoded_len: usize,
) -> Result<()> {
    let encoded_len = u64::try_from(encoded_len)
        .map_err(|_| LiosError::DataCorruption("encoded object is too large".to_string()))?;
    report.encoded_bytes_verified = report
        .encoded_bytes_verified
        .checked_add(encoded_len)
        .ok_or_else(|| {
            LiosError::DataCorruption("verified encoded byte count overflowed".to_string())
        })?;
    Ok(())
}

pub(super) fn verify_content_object_integrity(
    object: &ContentObject,
    key: &KeyFile,
    staging_dir: &Path,
    report: &mut CatalogIntegrityReport,
) -> Result<()> {
    let mut file_hasher = Sha256::new();
    let mut restored_size = 0u64;
    let StorageRef::V1(storage) = &object.storage;
    let expected_manifest = expected_v1_manifest(object, storage);
    let expected_manifest_size =
        envelope_encoded_len_v1(serde_json::to_vec(&expected_manifest)?.len())?;
    let encrypted_manifest = read_verified_encrypted_file(
        staging_dir,
        &storage.manifest_path,
        Some(&storage.manifest_encrypted_sha256),
        Some(expected_manifest_size),
    )?;
    validate_v1_manifest_bytes(
        object,
        storage,
        key,
        &encrypted_manifest,
        &expected_manifest,
    )?;
    add_verified_encoded_bytes(report, encrypted_manifest.len())?;
    let mut chunks = storage.chunks.iter().collect::<Vec<_>>();
    chunks.sort_by_key(|chunk| chunk.index);
    for chunk in chunks {
        if chunk.format_version != 1 {
            return Err(LiosError::Unsupported(format!(
                "unknown chunk format version: {}",
                chunk.format_version
            )));
        }
        let (input, _) =
            open_verified_staging_file(staging_dir, &chunk.path, Some(chunk.encoded_size))?;
        let chunk_id = parse_chunk_id_v1(&chunk.chunk_id)?;
        let writer = WholeFileHashingWriter::new(std::io::sink(), &mut file_hasher);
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
            .filter(|size| *size <= object.original_size)
            .ok_or_else(|| {
                LiosError::DataCorruption("verified file exceeds declared size".to_string())
            })?;
        report.chunks_verified = report.chunks_verified.checked_add(1).ok_or_else(|| {
            LiosError::DataCorruption("verified chunk count overflowed".to_string())
        })?;
        report.encoded_bytes_verified = report
            .encoded_bytes_verified
            .checked_add(stats.encoded_bytes)
            .ok_or_else(|| {
                LiosError::DataCorruption("verified encoded byte count overflowed".to_string())
            })?;
    }
    if restored_size != object.original_size
        || hex::encode(file_hasher.finalize()) != object.content_sha256
    {
        return Err(LiosError::Crypto);
    }
    Ok(())
}
