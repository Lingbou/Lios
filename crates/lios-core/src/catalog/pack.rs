use super::staging::is_link_or_junction;
use super::staging::read_verified_encrypted_file;
use super::*;

impl Catalog {
    pub fn pack_with_progress_and_report(
        source_path: PathBuf,
        key: &KeyFile,
        options: PackOptions,
        mut on_progress: impl FnMut(PackProgress),
    ) -> Result<PackOutcome> {
        Self::pack_with_optional_progress(source_path, key, options, Some(&mut on_progress), None)
    }

    pub fn pack_with_progress_and_report_interruptible(
        source_path: PathBuf,
        key: &KeyFile,
        options: PackOptions,
        mut on_progress: impl FnMut(PackProgress),
        mut should_cancel: impl FnMut() -> bool,
    ) -> Result<PackOutcome> {
        Self::pack_with_optional_progress(
            source_path,
            key,
            options,
            Some(&mut on_progress),
            Some(&mut should_cancel),
        )
    }

    fn pack_with_optional_progress<'a>(
        source_path: PathBuf,
        key: &KeyFile,
        options: PackOptions,
        on_progress: Option<&'a mut dyn FnMut(PackProgress)>,
        should_cancel: Option<&'a mut dyn FnMut() -> bool>,
    ) -> Result<PackOutcome> {
        if options.chunk_size == 0 {
            return Err(LiosError::Unsupported(
                "chunk size must be greater than zero".to_string(),
            ));
        }

        let source_kind = packable_path_kind(&source_path)?;
        let mut report = PackReport::default();
        if source_kind.is_none() {
            report.skipped_paths.push(skipped_link(&source_path));
            return Ok(PackOutcome::Skipped { report });
        }
        let name = file_name(&source_path)?;

        fs::create_dir_all(options.staging_dir.join(FILES_DIR))?;
        let mut tracker = PackProgressTracker::new(on_progress, should_cancel);
        tracker.ensure_not_canceled()?;
        tracker.add_total(pack_stats(&source_path, options.chunk_size)?);
        let mut plain = CatalogV1 {
            version: 1,
            root_id: String::new(),
            nodes: BTreeMap::new(),
            content_index: BTreeMap::new(),
            content_objects: BTreeMap::new(),
        };
        let root_id = pack_path_v1(
            &mut plain,
            &source_path,
            name.clone(),
            PathBuf::from(name),
            None,
            key,
            &options,
            &[],
            &mut tracker,
            &mut report,
        )?;
        plain.root_id = root_id;
        let encrypted_catalog_path = options.staging_dir.join(CATALOG_FILE);
        let catalog = Self {
            encrypted_catalog_path,
            staging_dir: options.staging_dir,
        };
        catalog.save_v1(&mut plain, key)?;

        Ok(PackOutcome::Packed { catalog, report })
    }
}

pub(super) fn pack_stats(path: &Path, chunk_size: usize) -> Result<PackStats> {
    let Some(path_kind) = packable_path_kind(path)? else {
        return Ok(PackStats {
            chunks: 0,
            bytes: 0,
        });
    };
    if path_kind == PackablePathKind::File {
        let len = source_metadata(path)?.len();
        if len == 0 {
            return Ok(PackStats {
                chunks: 1,
                bytes: 0,
            });
        }
        let chunk_size = chunk_size as u64;
        return Ok(PackStats {
            chunks: len.div_ceil(chunk_size),
            bytes: len,
        });
    }
    if path_kind == PackablePathKind::Directory {
        let mut total = PackStats {
            chunks: 0,
            bytes: 0,
        };
        for entry in source_directory_entries(path)? {
            let child = pack_stats(&entry.path(), chunk_size)?;
            total.chunks += child.chunks;
            total.bytes += child.bytes;
        }
        return Ok(total);
    }
    Ok(PackStats {
        chunks: 0,
        bytes: 0,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn pack_path_v1(
    catalog: &mut CatalogV1,
    path: &Path,
    name: String,
    relative_path: PathBuf,
    parent_id: Option<String>,
    key: &KeyFile,
    options: &PackOptions,
    remote_objects: &[StorageObject],
    progress: &mut PackProgressTracker<'_>,
    report: &mut PackReport,
) -> Result<String> {
    let path_kind = ensure_packable_path(path)?;
    let node_id = random_id();
    match path_kind {
        PackablePathKind::Directory => {
            report.packed_directories.push(SourceDirectorySnapshot {
                source_path: path.to_path_buf(),
                relative_path: relative_path.clone(),
            });
            catalog.nodes.insert(
                node_id.clone(),
                CatalogNodeV1 {
                    descriptor: NodeDescriptorV1 {
                        version: 1,
                        node_id: node_id.clone(),
                        parent_id,
                        name,
                        updated_at: timestamp(),
                        kind: NodeDescriptorKindV1::Directory,
                    },
                    descriptor_encrypted_sha256: None,
                },
            );
            let entries = source_directory_entries(path)?;
            for entry in entries {
                progress.ensure_not_canceled()?;
                let child_path = entry.path();
                let Some(_) = packable_path_kind(&child_path)? else {
                    report.skipped_paths.push(skipped_link(&child_path));
                    continue;
                };
                let child_name = file_name(&child_path)?;
                pack_path_v1(
                    catalog,
                    &child_path,
                    child_name.clone(),
                    relative_path.join(child_name),
                    Some(node_id.clone()),
                    key,
                    options,
                    remote_objects,
                    progress,
                    report,
                )?;
            }
        }
        PackablePathKind::File => {
            let (object_id, source_snapshot) = pack_content_object_v1(
                catalog,
                path,
                &relative_path,
                key,
                options,
                remote_objects,
                progress,
            )?;
            report.packed_files.push(source_snapshot);
            let object = catalog.content_objects.get(&object_id).ok_or_else(|| {
                LiosError::DataCorruption(format!("missing packed content object: {object_id}"))
            })?;
            catalog.nodes.insert(
                node_id.clone(),
                CatalogNodeV1 {
                    descriptor: NodeDescriptorV1 {
                        version: 1,
                        node_id: node_id.clone(),
                        parent_id,
                        name,
                        updated_at: timestamp(),
                        kind: NodeDescriptorKindV1::File {
                            object_id,
                            content_sha256: object.content_sha256.clone(),
                            original_size: object.original_size,
                        },
                    },
                    descriptor_encrypted_sha256: None,
                },
            );
        }
    }
    Ok(node_id)
}

pub(super) fn ensure_packable_path(path: &Path) -> Result<PackablePathKind> {
    packable_path_kind(path)?.ok_or_else(|| {
        LiosError::Unsupported(format!(
            "source path changed before packing: {}",
            path.display()
        ))
    })
}

pub(super) fn pack_content_object_v1(
    catalog: &mut CatalogV1,
    path: &Path,
    relative_path: &Path,
    key: &KeyFile,
    options: &PackOptions,
    remote_objects: &[StorageObject],
    progress: &mut PackProgressTracker<'_>,
) -> Result<(String, SourceFileSnapshot)> {
    ensure_packable_path_kind(path, PackablePathKind::File)?;
    let source_snapshot = snapshot_regular_file(path, relative_path)?;
    let object_id = random_id();
    let object_dir = options.staging_dir.join(FILES_DIR).join(&object_id);
    let chunks_dir = object_dir.join(FILE_CHUNKS_DIR);
    fs::create_dir_all(&chunks_dir)?;

    let result = (|| {
        let source = fs::File::open(path).map_err(|error| map_source_io_error(error, path))?;
        let mut source = BufReader::new(source);
        let mut file_hasher = Sha256::new();
        let mut chunks = Vec::new();
        let mut total_size = 0u64;

        loop {
            progress.ensure_not_canceled()?;
            let at_eof = source.fill_buf()?.is_empty();
            if at_eof && !chunks.is_empty() {
                break;
            }

            let chunk_id = ChunkIdV1::random();
            let chunk_id_hex = hex::encode(chunk_id.as_bytes());
            let relative_path =
                format!("{FILES_DIR}/{object_id}/{FILE_CHUNKS_DIR}/{chunk_id_hex}.lios");
            let chunk_path = options.staging_dir.join(&relative_path);
            let mut temp = SiblingTempFile::create(&chunk_path, ".lios-tmp")?;
            let should_compress = !is_precompressed_path(path);
            let stats = if at_eof {
                encode_chunk_stream_with_compression_and_whole_hasher_v1(
                    key,
                    chunk_id,
                    std::io::empty(),
                    temp.file_mut(),
                    should_compress,
                    &mut file_hasher,
                )?
            } else {
                let limited = source.by_ref().take(options.chunk_size as u64);
                encode_chunk_stream_with_compression_and_whole_hasher_v1(
                    key,
                    chunk_id,
                    limited,
                    temp.file_mut(),
                    should_compress,
                    &mut file_hasher,
                )?
            };
            temp.persist_new(&chunk_path)?;
            total_size = total_size
                .checked_add(stats.original_bytes)
                .ok_or_else(|| LiosError::Unsupported("file is too large".to_string()))?;
            chunks.push(V1ChunkRef {
                index: chunks.len(),
                chunk_id: chunk_id_hex,
                path: relative_path,
                original_size: stats.original_bytes,
                original_sha256: hex::encode(stats.original_sha256),
                encoded_size: stats.encoded_bytes,
                encoded_sha256: hex::encode(stats.encoded_sha256),
                format_version: 1,
            });
            progress.complete_chunk(stats.original_bytes)?;
            if at_eof {
                break;
            }
        }

        verify_source_file_unchanged(&source_snapshot)?;
        let content_sha256 = hex::encode(file_hasher.finalize());
        let candidate_ids = content_object_candidates(catalog, &content_sha256);
        let mut unavailable_object_ids = Vec::new();
        for existing_object_id in candidate_ids {
            if existing_content_is_locally_available(
                catalog,
                &existing_object_id,
                key,
                &options.staging_dir,
            )? {
                catalog
                    .content_index
                    .insert(content_sha256.clone(), existing_object_id.clone());
                fs::remove_dir_all(&object_dir)?;
                return Ok((existing_object_id, source_snapshot));
            }
            let existing_object = &catalog.content_objects[&existing_object_id];
            if existing_content_is_remotely_available(existing_object, remote_objects)?
                && clear_staged_content_files(existing_object, &options.staging_dir)?
            {
                catalog
                    .content_index
                    .insert(content_sha256.clone(), existing_object_id.clone());
                fs::remove_dir_all(&object_dir)?;
                return Ok((existing_object_id, source_snapshot));
            }
            unavailable_object_ids.push(existing_object_id);
        }

        let manifest = ObjectManifestV1 {
            version: 1,
            format_version: 1,
            object_id: object_id.clone(),
            content_sha256: content_sha256.clone(),
            original_size: total_size,
            chunks: chunks.clone(),
        };
        let manifest_plaintext = serde_json::to_vec(&manifest)?;
        let encrypted_manifest =
            encrypt_envelope_v1(key, EnvelopeKindV1::Manifest, &manifest_plaintext)?;
        let manifest_path = format!("{FILES_DIR}/{object_id}/{FILE_MANIFEST}");
        write_atomic_immutable(
            &options.staging_dir.join(&manifest_path),
            &encrypted_manifest,
        )?;
        let content = ContentObject {
            object_id: object_id.clone(),
            content_sha256: content_sha256.clone(),
            original_size: total_size,
            storage: StorageRef::V1(V1StorageRef {
                manifest_path,
                manifest_encrypted_sha256: sha256_hex(&encrypted_manifest),
                chunks,
            }),
        };
        catalog
            .content_index
            .insert(content_sha256, object_id.clone());
        catalog.content_objects.insert(object_id.clone(), content);
        for unavailable_object_id in unavailable_object_ids {
            replace_content_object_references(catalog, &unavailable_object_id, &object_id);
            catalog.content_objects.remove(&unavailable_object_id);
        }
        Ok((object_id.clone(), source_snapshot))
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&object_dir);
    }
    result
}

pub(super) fn existing_content_is_locally_available(
    catalog: &CatalogV1,
    object_id: &str,
    key: &KeyFile,
    staging_dir: &Path,
) -> Result<bool> {
    let object = catalog.content_objects.get(object_id).ok_or_else(|| {
        LiosError::DataCorruption(format!("content index object is missing: {object_id}"))
    })?;
    let StorageRef::V1(storage) = &object.storage;
    let expected_manifest = expected_v1_manifest(object, storage);
    let manifest_path = staging_dir.join(&storage.manifest_path);
    let metadata = match fs::symlink_metadata(&manifest_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if is_link_or_junction(&manifest_path, &metadata)? || !metadata.is_file() {
        return Ok(false);
    }
    let encrypted = fs::read(&manifest_path)?;
    if sha256_hex(&encrypted) != storage.manifest_encrypted_sha256 {
        return Ok(false);
    }
    let Ok(plaintext) = decrypt_envelope_v1(key, EnvelopeKindV1::Manifest, &encrypted) else {
        return Ok(false);
    };
    let Ok(manifest) = serde_json::from_slice::<ObjectManifestV1>(&plaintext) else {
        return Ok(false);
    };
    if manifest != expected_manifest {
        return Ok(false);
    }
    for chunk in &storage.chunks {
        let path = staging_dir.join(&chunk.path);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if is_link_or_junction(&path, &metadata)?
            || !metadata.is_file()
            || metadata.len() != chunk.encoded_size
            || crate::hash::sha256_file(&path)? != chunk.encoded_sha256
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn content_object_candidates(catalog: &CatalogV1, content_sha256: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Some(indexed) = catalog.content_index.get(content_sha256) {
        candidates.push(indexed.clone());
    }
    for (object_id, object) in &catalog.content_objects {
        if object.content_sha256 == content_sha256 && !candidates.contains(object_id) {
            candidates.push(object_id.clone());
        }
    }
    candidates
}

pub(super) fn existing_content_is_remotely_available(
    object: &ContentObject,
    remote_objects: &[StorageObject],
) -> Result<bool> {
    let StorageRef::V1(storage) = &object.storage;
    let expected_manifest = expected_v1_manifest(object, storage);
    let manifest_size = envelope_encoded_len_v1(serde_json::to_vec(&expected_manifest)?.len())?;
    if !remote_object_matches(
        remote_objects,
        &storage.manifest_path,
        manifest_size,
        &storage.manifest_encrypted_sha256,
    ) {
        return Ok(false);
    }
    Ok(storage.chunks.iter().all(|chunk| {
        remote_object_matches(
            remote_objects,
            &chunk.path,
            chunk.encoded_size,
            &chunk.encoded_sha256,
        )
    }))
}

pub(super) fn remote_object_matches(
    remote_objects: &[StorageObject],
    path: &str,
    expected_size: u64,
    expected_sha256: &str,
) -> bool {
    remote_objects.iter().any(|object| {
        object.path == path
            && object.size == expected_size
            && object.sha256.as_deref() == Some(expected_sha256)
    })
}

pub(super) fn clear_staged_content_files(
    object: &ContentObject,
    staging_dir: &Path,
) -> Result<bool> {
    let StorageRef::V1(storage) = &object.storage;
    let paths = std::iter::once(storage.manifest_path.as_str())
        .chain(storage.chunks.iter().map(|chunk| chunk.path.as_str()))
        .collect::<Vec<_>>();
    for relative_path in paths {
        let path = staging_dir.join(relative_path);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if is_link_or_junction(&path, &metadata)? || !metadata.is_file() {
            return Ok(false);
        }
        fs::remove_file(path)?;
    }
    Ok(true)
}

pub(super) fn replace_content_object_references(
    catalog: &mut CatalogV1,
    unavailable_object_id: &str,
    replacement_object_id: &str,
) {
    for node in catalog.nodes.values_mut() {
        let NodeDescriptorKindV1::File { object_id, .. } = &mut node.descriptor.kind else {
            continue;
        };
        if object_id == unavailable_object_id {
            *object_id = replacement_object_id.to_string();
            node.descriptor_encrypted_sha256 = None;
        }
    }
}

pub(super) fn snapshot_source_path(
    path: &Path,
    relative_path: &Path,
    report: &mut SourceSnapshotReport,
) -> Result<()> {
    let Some(kind) = packable_path_kind(path)? else {
        report.skipped_paths.push(skipped_link(path));
        return Ok(());
    };
    match kind {
        PackablePathKind::File => {
            report
                .files
                .push(snapshot_regular_file(path, relative_path)?);
        }
        PackablePathKind::Directory => {
            report.directories.push(SourceDirectorySnapshot {
                source_path: path.to_path_buf(),
                relative_path: relative_path.to_path_buf(),
            });
            let entries = source_directory_entries(path)?;
            for entry in entries {
                let child_path = entry.path();
                let child_relative = relative_path.join(file_name(&child_path)?);
                snapshot_source_path(&child_path, &child_relative, report)?;
            }
        }
    }
    Ok(())
}

pub(super) fn snapshot_regular_file(
    path: &Path,
    relative_path: &Path,
) -> Result<SourceFileSnapshot> {
    let metadata = source_metadata(path)?;
    let modified = metadata
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| {
            LiosError::Unsupported(format!(
                "source file modification time predates the Unix epoch: {}",
                path.display()
            ))
        })?;
    let modified_at_ns = i64::try_from(modified.as_nanos()).map_err(|_| {
        LiosError::Unsupported(format!(
            "source file modification time is out of range: {}",
            path.display()
        ))
    })?;
    Ok(SourceFileSnapshot {
        source_path: path.to_path_buf(),
        relative_path: relative_path.to_path_buf(),
        size: metadata.len(),
        modified_at_ns: Some(modified_at_ns),
    })
}

pub(super) fn source_metadata(path: &Path) -> Result<fs::Metadata> {
    fs::symlink_metadata(path).map_err(|error| map_source_io_error(error, path))
}

pub(super) fn source_directory_entries(path: &Path) -> Result<Vec<fs::DirEntry>> {
    let entries = fs::read_dir(path).map_err(|error| map_source_io_error(error, path))?;
    let mut collected = Vec::new();
    for entry in entries {
        collected.push(entry.map_err(|error| map_source_io_error(error, path))?);
    }
    collected.sort_by_key(|entry| entry.path());
    Ok(collected)
}

pub(super) fn map_source_io_error(error: std::io::Error, path: &Path) -> LiosError {
    if error.kind() == std::io::ErrorKind::NotFound {
        return LiosError::Unsupported(format!("source path no longer exists: {}", path.display()));
    }
    error.into()
}

pub(super) fn packable_path_kind(path: &Path) -> Result<Option<PackablePathKind>> {
    let metadata = source_metadata(path)?;
    if is_link_or_junction(path, &metadata)? {
        return Ok(None);
    }
    if metadata.is_dir() {
        Ok(Some(PackablePathKind::Directory))
    } else if metadata.is_file() {
        Ok(Some(PackablePathKind::File))
    } else {
        Err(LiosError::Unsupported(format!(
            "source path is not a file or directory: {}",
            path.display()
        )))
    }
}

pub(super) fn ensure_packable_path_kind(path: &Path, expected: PackablePathKind) -> Result<()> {
    match packable_path_kind(path)? {
        Some(actual) if actual == expected => Ok(()),
        _ => Err(LiosError::Unsupported(format!(
            "source path changed before packing: {}",
            path.display()
        ))),
    }
}

pub(super) fn should_skip_link(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => is_link_or_junction(path, &metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn skipped_link(path: &Path) -> SkippedPath {
    SkippedPath {
        path: path.to_path_buf(),
        reason: SkippedPathReason::SymbolicLinkOrJunction,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PackablePathKind {
    Directory,
    File,
}

pub(super) struct PackProgressTracker<'a> {
    completed_chunks: u64,
    total_chunks: u64,
    completed_bytes: u64,
    total_bytes: u64,
    on_progress: Option<&'a mut dyn FnMut(PackProgress)>,
    should_cancel: Option<&'a mut dyn FnMut() -> bool>,
}

impl<'a> PackProgressTracker<'a> {
    pub(super) fn new(
        on_progress: Option<&'a mut dyn FnMut(PackProgress)>,
        should_cancel: Option<&'a mut dyn FnMut() -> bool>,
    ) -> Self {
        Self {
            completed_chunks: 0,
            total_chunks: 0,
            completed_bytes: 0,
            total_bytes: 0,
            on_progress,
            should_cancel,
        }
    }

    pub(super) fn add_total(&mut self, stats: PackStats) {
        self.total_chunks += stats.chunks;
        self.total_bytes += stats.bytes;
        self.emit();
    }

    pub(super) fn ensure_not_canceled(&mut self) -> Result<()> {
        if self
            .should_cancel
            .as_mut()
            .is_some_and(|should_cancel| should_cancel())
        {
            return Err(LiosError::Unsupported("packing canceled".to_string()));
        }
        Ok(())
    }

    pub(super) fn complete_chunk(&mut self, bytes: u64) -> Result<()> {
        self.ensure_not_canceled()?;
        self.completed_chunks += 1;
        self.completed_bytes += bytes;
        self.emit();
        Ok(())
    }

    pub(super) fn emit(&mut self) {
        if let Some(callback) = self.on_progress.as_mut() {
            callback(PackProgress {
                completed_chunks: self.completed_chunks,
                total_chunks: self.total_chunks,
                completed_bytes: self.completed_bytes,
                total_bytes: self.total_bytes,
            });
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct PackStats {
    pub(super) chunks: u64,
    pub(super) bytes: u64,
}

pub(super) struct WholeFileHashingWriter<'a, W> {
    inner: W,
    hasher: &'a mut Sha256,
}

impl<'a, W> WholeFileHashingWriter<'a, W> {
    pub(super) fn new(inner: W, hasher: &'a mut Sha256) -> Self {
        Self { inner, hasher }
    }
}

impl<W: Write> Write for WholeFileHashingWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub(super) fn expected_v1_manifest(
    object: &ContentObject,
    storage: &V1StorageRef,
) -> ObjectManifestV1 {
    ObjectManifestV1 {
        version: 1,
        format_version: 1,
        object_id: object.object_id.clone(),
        content_sha256: object.content_sha256.clone(),
        original_size: object.original_size,
        chunks: storage.chunks.clone(),
    }
}

pub(super) fn validate_v1_manifest(
    object: &ContentObject,
    storage: &V1StorageRef,
    key: &KeyFile,
    staging_dir: &Path,
) -> Result<()> {
    let expected = expected_v1_manifest(object, storage);
    let encrypted = read_verified_encrypted_file(
        staging_dir,
        &storage.manifest_path,
        Some(&storage.manifest_encrypted_sha256),
        None,
    )?;
    validate_v1_manifest_bytes(object, storage, key, &encrypted, &expected)
}

pub(super) fn validate_v1_manifest_bytes(
    object: &ContentObject,
    storage: &V1StorageRef,
    key: &KeyFile,
    encrypted: &[u8],
    expected: &ObjectManifestV1,
) -> Result<()> {
    let plaintext = decrypt_envelope_v1(key, EnvelopeKindV1::Manifest, encrypted)?;
    let manifest: ObjectManifestV1 = serde_json::from_slice(&plaintext)?;
    if manifest.version != 1 {
        return Err(LiosError::Unsupported(format!(
            "unknown manifest version: {}",
            manifest.version
        )));
    }
    if manifest.format_version != 1 {
        return Err(LiosError::Unsupported(format!(
            "unknown manifest format version: {}",
            manifest.format_version
        )));
    }
    if manifest != *expected {
        return Err(LiosError::DataCorruption(format!(
            "content manifest mismatch: {}",
            object.object_id
        )));
    }
    if storage.manifest_encrypted_sha256 != sha256_hex(encrypted) {
        return Err(LiosError::Crypto);
    }
    Ok(())
}

pub(super) fn parse_chunk_id_v1(value: &str) -> Result<ChunkIdV1> {
    let bytes =
        hex::decode(value).map_err(|_| LiosError::InvalidV1Format("invalid chunk id encoding"))?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| LiosError::InvalidV1Format("invalid chunk id length"))?;
    Ok(ChunkIdV1::from_bytes(bytes))
}
