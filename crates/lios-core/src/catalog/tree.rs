use super::names::*;
use super::pack::{
    expected_v1_manifest, pack_path_v1, pack_stats, packable_path_kind, should_skip_link,
    skipped_link, PackProgressTracker, PackStats,
};
use super::*;

impl Catalog {
    pub fn search(&self, query: &str, key: &KeyFile) -> Result<Vec<DriveItem>> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let loaded = self.load_catalog_v1(key)?;
        let mut matches = Vec::new();
        collect_search_matches_v1(
            &loaded.catalog,
            &loaded.catalog.root_id,
            &query,
            &mut matches,
        )?;
        Ok(matches)
    }

    pub fn create_folder(&self, parent_id: &str, name: &str, key: &KeyFile) -> Result<()> {
        let name = normalize_name(name)?;
        let mut loaded = self.load_catalog_v1(key)?;
        ensure_directory_v1(&loaded.catalog, parent_id)?;
        if child_ids(&loaded.catalog, parent_id)
            .into_iter()
            .any(|id| windows_names_equal(&loaded.catalog.nodes[id].descriptor.name, &name))
        {
            return Err(LiosError::Unsupported(format!(
                "folder already contains {name}"
            )));
        }
        let node_id = random_id();
        loaded.catalog.nodes.insert(
            node_id.clone(),
            CatalogNodeV1 {
                descriptor: NodeDescriptorV1 {
                    version: 1,
                    node_id,
                    parent_id: Some(parent_id.to_string()),
                    name,
                    updated_at: timestamp(),
                    kind: NodeDescriptorKindV1::Directory,
                },
                descriptor_encrypted_sha256: None,
            },
        );
        mark_node_updated(&mut loaded.catalog, parent_id)?;
        prepare_catalog_for_v1_write(&mut loaded)?;
        self.save_v1(&mut loaded.catalog, key)
    }

    pub fn rename_node(&self, node_id: &str, new_name: &str, key: &KeyFile) -> Result<()> {
        let new_name = normalize_name(new_name)?;
        let mut loaded = self.load_catalog_v1(key)?;
        let parent_id = catalog_node(&loaded.catalog, node_id)?
            .descriptor
            .parent_id
            .clone();
        if let Some(parent_id) = parent_id {
            if child_ids(&loaded.catalog, &parent_id)
                .into_iter()
                .any(|id| {
                    id != node_id
                        && windows_names_equal(&loaded.catalog.nodes[id].descriptor.name, &new_name)
                })
            {
                return Err(LiosError::Unsupported(format!(
                    "folder already contains {new_name}"
                )));
            }
        }
        let node =
            loaded.catalog.nodes.get_mut(node_id).ok_or_else(|| {
                LiosError::Unsupported(format!("catalog node not found: {node_id}"))
            })?;
        node.descriptor.name = new_name;
        node.descriptor.updated_at = timestamp();
        node.descriptor_encrypted_sha256 = None;
        prepare_catalog_for_v1_write(&mut loaded)?;
        self.save_v1(&mut loaded.catalog, key)
    }

    pub fn move_node(
        &self,
        node_id: &str,
        new_parent_id: &str,
        new_name: &str,
        key: &KeyFile,
    ) -> Result<()> {
        let new_name = normalize_name(new_name)?;
        let mut loaded = self.load_catalog_v1(key)?;
        if node_id == loaded.catalog.root_id {
            return Err(LiosError::Unsupported(
                "cannot move the Catalog root".to_string(),
            ));
        }
        ensure_directory_v1(&loaded.catalog, new_parent_id)?;
        let mut descendants = HashSet::new();
        collect_descendant_ids(&loaded.catalog, node_id, &mut descendants);
        if descendants.contains(new_parent_id) {
            return Err(LiosError::Unsupported(
                "cannot move a directory into itself".to_string(),
            ));
        }
        if child_ids(&loaded.catalog, new_parent_id)
            .into_iter()
            .any(|id| {
                id != node_id
                    && windows_names_equal(&loaded.catalog.nodes[id].descriptor.name, &new_name)
            })
        {
            return Err(LiosError::Unsupported(format!(
                "folder already contains {new_name}"
            )));
        }
        let old_parent = catalog_node(&loaded.catalog, node_id)?
            .descriptor
            .parent_id
            .clone();
        let node =
            loaded.catalog.nodes.get_mut(node_id).ok_or_else(|| {
                LiosError::Unsupported(format!("catalog node not found: {node_id}"))
            })?;
        node.descriptor.parent_id = Some(new_parent_id.to_string());
        node.descriptor.name = new_name;
        node.descriptor.updated_at = timestamp();
        node.descriptor_encrypted_sha256 = None;
        if let Some(old_parent) = old_parent {
            mark_node_updated(&mut loaded.catalog, &old_parent)?;
        }
        mark_node_updated(&mut loaded.catalog, new_parent_id)?;
        prepare_catalog_for_v1_write(&mut loaded)?;
        self.save_v1(&mut loaded.catalog, key)
    }

    pub fn delete_nodes(&self, node_ids: &[String], key: &KeyFile) -> Result<()> {
        let mut loaded = self.load_catalog_v1(key)?;
        let ids = node_ids
            .iter()
            .filter(|id| id.as_str() != loaded.catalog.root_id)
            .cloned()
            .collect::<HashSet<_>>();
        let mut remove = HashSet::new();
        for id in ids {
            collect_descendant_ids(&loaded.catalog, &id, &mut remove);
        }
        loaded.catalog.nodes.retain(|id, _| !remove.contains(id));
        prune_unreferenced_content(&mut loaded.catalog);
        prepare_catalog_for_v1_write(&mut loaded)?;
        self.save_v1(&mut loaded.catalog, key)
    }

    pub fn preview_upload_conflicts(
        &self,
        parent_id: &str,
        paths: &[PathBuf],
        key: &KeyFile,
    ) -> Result<Vec<UploadConflict>> {
        let loaded = self.load_catalog_v1(key)?;
        ensure_directory_v1(&loaded.catalog, parent_id)?;
        let mut conflicts = Vec::new();
        for path in paths {
            let target_name = file_name(path)?;
            if should_skip_link(path)? {
                continue;
            }
            if let Some(existing_id) =
                child_ids(&loaded.catalog, parent_id)
                    .into_iter()
                    .find(|id| {
                        windows_names_equal(
                            &loaded.catalog.nodes[*id].descriptor.name,
                            &target_name,
                        )
                    })
            {
                let existing = &loaded.catalog.nodes[existing_id].descriptor;
                conflicts.push(UploadConflict {
                    source_path: path.display().to_string(),
                    target_name,
                    existing_node_id: existing.node_id.clone(),
                    kind: if path.is_dir() {
                        DriveItemKind::Directory
                    } else {
                        DriveItemKind::File
                    },
                });
            }
        }
        Ok(conflicts)
    }

    pub fn add_paths_to_folder_with_remote_inventory(
        &self,
        parent_id: &str,
        paths: &[PathBuf],
        resolutions: &[ConflictResolution],
        key: &KeyFile,
        options: PackOptions,
        remote_objects: &[StorageObject],
    ) -> Result<()> {
        let report = self.add_paths_to_folder_with_optional_progress(
            parent_id,
            paths,
            resolutions,
            key,
            options,
            remote_objects,
            None,
            None,
        )?;
        report.ensure_no_skipped_paths()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_paths_to_folder_with_remote_inventory_and_progress_and_report(
        &self,
        parent_id: &str,
        paths: &[PathBuf],
        resolutions: &[ConflictResolution],
        key: &KeyFile,
        options: PackOptions,
        remote_objects: &[StorageObject],
        mut on_progress: impl FnMut(PackProgress),
    ) -> Result<PackReport> {
        self.add_paths_to_folder_with_optional_progress(
            parent_id,
            paths,
            resolutions,
            key,
            options,
            remote_objects,
            Some(&mut on_progress),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn add_paths_to_folder_with_optional_progress<'a>(
        &self,
        parent_id: &str,
        paths: &[PathBuf],
        resolutions: &[ConflictResolution],
        key: &KeyFile,
        options: PackOptions,
        remote_objects: &[StorageObject],
        on_progress: Option<&'a mut dyn FnMut(PackProgress)>,
        should_cancel: Option<&'a mut dyn FnMut() -> bool>,
    ) -> Result<PackReport> {
        if options.chunk_size == 0 {
            return Err(LiosError::Unsupported(
                "chunk size must be greater than zero".to_string(),
            ));
        }
        fs::create_dir_all(options.staging_dir.join(FILES_DIR))?;
        let mut loaded = self.load_catalog_v1(key)?;
        ensure_directory_v1(&loaded.catalog, parent_id)?;
        let mut tracker = PackProgressTracker::new(on_progress, should_cancel);
        let mut report = PackReport::default();
        let resolution_by_source = resolutions
            .iter()
            .map(|resolution| (resolution.source_path.as_str(), resolution.action.clone()))
            .collect::<HashMap<_, _>>();

        let mut total_stats = PackStats {
            chunks: 0,
            bytes: 0,
        };
        for path in paths {
            tracker.ensure_not_canceled()?;
            let target_name = file_name(path)?;
            let Some(_) = packable_path_kind(path)? else {
                continue;
            };
            let source_key = path.display().to_string();
            let conflict_action = if child_ids(&loaded.catalog, parent_id).into_iter().any(|id| {
                windows_names_equal(&loaded.catalog.nodes[id].descriptor.name, &target_name)
            }) {
                Some(
                    resolution_by_source
                        .get(source_key.as_str())
                        .cloned()
                        .ok_or_else(|| {
                            LiosError::Unsupported(format!(
                                "upload conflict was not resolved: {target_name}"
                            ))
                        })?,
                )
            } else {
                None
            };
            if matches!(conflict_action, Some(ConflictAction::Skip)) {
                continue;
            }
            let stats = pack_stats(path, options.chunk_size)?;
            total_stats.chunks += stats.chunks;
            total_stats.bytes += stats.bytes;
        }
        if total_stats.chunks > 0 || total_stats.bytes > 0 {
            tracker.add_total(total_stats);
        }

        for path in paths {
            tracker.ensure_not_canceled()?;
            let source_name = file_name(path)?;
            let source_relative_path = PathBuf::from(&source_name);
            let mut target_name = source_name;
            let Some(_) = packable_path_kind(path)? else {
                report.skipped_paths.push(skipped_link(path));
                continue;
            };
            let source_key = path.display().to_string();
            let existing_id = child_ids(&loaded.catalog, parent_id)
                .into_iter()
                .find(|id| {
                    windows_names_equal(&loaded.catalog.nodes[*id].descriptor.name, &target_name)
                })
                .cloned();
            let conflict_action = if existing_id.is_some() {
                Some(
                    resolution_by_source
                        .get(source_key.as_str())
                        .cloned()
                        .ok_or_else(|| {
                            LiosError::Unsupported(format!(
                                "upload conflict was not resolved: {target_name}"
                            ))
                        })?,
                )
            } else {
                None
            };

            match conflict_action {
                Some(ConflictAction::Skip) => continue,
                Some(ConflictAction::KeepBoth) => {
                    target_name = available_name(
                        &child_ids(&loaded.catalog, parent_id)
                            .into_iter()
                            .map(|id| loaded.catalog.nodes[id].descriptor.name.as_str())
                            .collect::<Vec<_>>(),
                        &target_name,
                    );
                }
                Some(ConflictAction::Replace) => {
                    if let Some(existing_id) = existing_id {
                        let mut remove = HashSet::new();
                        collect_descendant_ids(&loaded.catalog, &existing_id, &mut remove);
                        loaded.catalog.nodes.retain(|id, _| !remove.contains(id));
                    }
                }
                None => {}
            }

            pack_path_v1(
                &mut loaded.catalog,
                path,
                target_name,
                source_relative_path,
                Some(parent_id.to_string()),
                key,
                &options,
                remote_objects,
                &mut tracker,
                &mut report,
            )?;
            mark_node_updated(&mut loaded.catalog, parent_id)?;
        }
        prune_unreferenced_content(&mut loaded.catalog);
        prepare_catalog_for_v1_write(&mut loaded)?;
        self.save_v1(&mut loaded.catalog, key)?;
        Ok(report)
    }
}

pub(super) fn catalog_node<'a>(catalog: &'a CatalogV1, id: &str) -> Result<&'a CatalogNodeV1> {
    catalog
        .nodes
        .get(id)
        .ok_or_else(|| LiosError::Unsupported(format!("catalog node not found: {id}")))
}

pub(super) fn ensure_directory_v1(catalog: &CatalogV1, id: &str) -> Result<()> {
    match catalog_node(catalog, id)?.descriptor.kind {
        NodeDescriptorKindV1::Directory => Ok(()),
        NodeDescriptorKindV1::File { .. } => Err(LiosError::Unsupported(
            "catalog node is not a directory".to_string(),
        )),
    }
}

pub(super) fn child_ids<'a>(catalog: &'a CatalogV1, parent_id: &str) -> Vec<&'a String> {
    let mut children = catalog
        .nodes
        .iter()
        .filter(|(_, node)| node.descriptor.parent_id.as_deref() == Some(parent_id))
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    children.sort_by(|left, right| {
        let left = &catalog.nodes[*left].descriptor;
        let right = &catalog.nodes[*right].descriptor;
        let left_dir = matches!(left.kind, NodeDescriptorKindV1::Directory);
        let right_dir = matches!(right.kind, NodeDescriptorKindV1::Directory);
        right_dir
            .cmp(&left_dir)
            .then_with(|| sort_name_key(&left.name).cmp(&sort_name_key(&right.name)))
    });
    children
}

pub(super) fn tree_node_v1(catalog: &CatalogV1, node_id: &str) -> Result<CatalogTreeNode> {
    let node = catalog_node(catalog, node_id)?;
    let kind = match &node.descriptor.kind {
        NodeDescriptorKindV1::Directory => CatalogTreeNodeKind::Directory {
            children: child_ids(catalog, node_id)
                .into_iter()
                .map(|child_id| tree_node_v1(catalog, child_id))
                .collect::<Result<Vec<_>>>()?,
        },
        NodeDescriptorKindV1::File {
            original_size,
            content_sha256,
            object_id,
        } => {
            let object = catalog.content_objects.get(object_id).ok_or_else(|| {
                LiosError::DataCorruption(format!("missing content object: {object_id}"))
            })?;
            CatalogTreeNodeKind::File {
                original_size: *original_size,
                sha256: content_sha256.clone(),
                object_id: object_id.clone(),
                chunk_count: storage_chunk_count(&object.storage),
            }
        }
    };
    Ok(CatalogTreeNode {
        id: node_id.to_string(),
        name: node.descriptor.name.clone(),
        updated_at: node.descriptor.updated_at.clone(),
        kind,
    })
}

pub(super) fn drive_item_v1(catalog: &CatalogV1, node_id: &str) -> Result<DriveItem> {
    let node = catalog_node(catalog, node_id)?;
    match &node.descriptor.kind {
        NodeDescriptorKindV1::Directory => Ok(DriveItem {
            id: node_id.to_string(),
            name: node.descriptor.name.clone(),
            kind: DriveItemKind::Directory,
            size: 0,
            updated_at: node.descriptor.updated_at.clone(),
            children_count: child_ids(catalog, node_id).len(),
        }),
        NodeDescriptorKindV1::File { original_size, .. } => Ok(DriveItem {
            id: node_id.to_string(),
            name: node.descriptor.name.clone(),
            kind: DriveItemKind::File,
            size: *original_size,
            updated_at: node.descriptor.updated_at.clone(),
            children_count: 0,
        }),
    }
}

pub(super) fn collect_search_matches_v1(
    catalog: &CatalogV1,
    node_id: &str,
    query: &str,
    matches: &mut Vec<DriveItem>,
) -> Result<()> {
    let node = catalog_node(catalog, node_id)?;
    if node.descriptor.name.to_lowercase().contains(query) {
        matches.push(drive_item_v1(catalog, node_id)?);
    }
    for child_id in child_ids(catalog, node_id) {
        collect_search_matches_v1(catalog, child_id, query, matches)?;
    }
    Ok(())
}

pub(super) fn mark_node_updated(catalog: &mut CatalogV1, node_id: &str) -> Result<()> {
    let node = catalog
        .nodes
        .get_mut(node_id)
        .ok_or_else(|| LiosError::Unsupported(format!("catalog node not found: {node_id}")))?;
    node.descriptor.updated_at = timestamp();
    node.descriptor_encrypted_sha256 = None;
    Ok(())
}

pub(super) fn collect_descendant_ids(
    catalog: &CatalogV1,
    node_id: &str,
    ids: &mut HashSet<String>,
) {
    if !catalog.nodes.contains_key(node_id) || !ids.insert(node_id.to_string()) {
        return;
    }
    for child_id in child_ids(catalog, node_id) {
        collect_descendant_ids(catalog, child_id, ids);
    }
}

pub(super) fn prune_unreferenced_content(catalog: &mut CatalogV1) {
    let referenced = catalog
        .nodes
        .values()
        .filter_map(|node| match &node.descriptor.kind {
            NodeDescriptorKindV1::File { object_id, .. } => Some(object_id.clone()),
            NodeDescriptorKindV1::Directory => None,
        })
        .collect::<HashSet<_>>();
    catalog
        .content_objects
        .retain(|object_id, _| referenced.contains(object_id));
    rebuild_content_index(catalog);
}

pub(super) fn rebuild_content_index(catalog: &mut CatalogV1) {
    catalog.content_index.clear();
    for (object_id, object) in &catalog.content_objects {
        catalog
            .content_index
            .entry(object.content_sha256.clone())
            .or_insert_with(|| object_id.clone());
    }
}

pub(super) fn storage_chunk_count(storage: &StorageRef) -> usize {
    let StorageRef::V1(storage) = storage;
    storage.chunks.len()
}

pub(super) fn collect_content_remote_files(
    object: &ContentObject,
    files: &mut Vec<CatalogRemoteFile>,
) -> Result<()> {
    let StorageRef::V1(storage) = &object.storage;
    let manifest = expected_v1_manifest(object, storage);
    files.push(CatalogRemoteFile {
        path: storage.manifest_path.clone(),
        expected_size: Some(envelope_encoded_len_v1(
            serde_json::to_vec(&manifest)?.len(),
        )?),
        sha256: Some(storage.manifest_encrypted_sha256.clone()),
    });
    files.extend(storage.chunks.iter().map(|chunk| CatalogRemoteFile {
        path: chunk.path.clone(),
        expected_size: Some(chunk.encoded_size),
        sha256: Some(chunk.encoded_sha256.clone()),
    }));
    Ok(())
}

pub(super) fn is_managed_integrity_path(path: &str) -> bool {
    path == CATALOG_FILE || path.starts_with("objects/") || path.starts_with("recovery/nodes/")
}
