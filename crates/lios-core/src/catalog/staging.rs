use std::fs;
use std::io::Read;
use std::path::Path;

use super::names::validate_remote_object_path;
use super::*;

#[cfg(windows)]
fn open_staging_file(path: &Path) -> Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

    Ok(fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?)
}

#[cfg(not(windows))]
fn open_staging_file(path: &Path) -> Result<fs::File> {
    Ok(fs::File::open(path)?)
}

#[cfg(windows)]
fn opened_file_is_link_or_junction(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn opened_file_is_link_or_junction(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

pub(super) fn read_verified_encrypted_file(
    staging_dir: &Path,
    relative_path: &str,
    expected_sha256: Option<&str>,
    expected_size: Option<u64>,
) -> Result<Vec<u8>> {
    let (mut file, opened_size) =
        open_verified_staging_file(staging_dir, relative_path, expected_size)?;
    let mut encrypted = Vec::new();
    file.read_to_end(&mut encrypted)?;
    if u64::try_from(encrypted.len()).ok() != Some(opened_size) {
        return Err(LiosError::Crypto);
    }
    if expected_sha256.is_some_and(|expected| sha256_hex(&encrypted) != expected) {
        return Err(LiosError::Crypto);
    }
    Ok(encrypted)
}

pub(super) fn open_verified_staging_file(
    staging_dir: &Path,
    relative_path: &str,
    expected_size: Option<u64>,
) -> Result<(fs::File, u64)> {
    validate_remote_object_path(relative_path)?;
    let path = staging_dir.join(relative_path);
    #[cfg(windows)]
    let opened_staging_path = opened_windows_staging_path(staging_dir)?;
    ensure_staging_descendants_safe(staging_dir, &path)?;
    let file = open_staging_file(&path)?;
    let metadata = file.metadata()?;
    if opened_file_is_link_or_junction(&metadata) || !metadata.is_file() {
        return Err(LiosError::DataCorruption(format!(
            "encrypted object is not a regular file: {}",
            path.display()
        )));
    }
    #[cfg(windows)]
    ensure_windows_opened_path_matches(&file, &opened_staging_path, relative_path)?;
    if expected_size.is_some_and(|size| metadata.len() != size) {
        return Err(LiosError::Crypto);
    }
    Ok((file, metadata.len()))
}

#[cfg(windows)]
pub(super) fn opened_windows_staging_path(staging_dir: &Path) -> Result<String> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let directory = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(staging_dir)?;
    let metadata = directory.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_dir() {
        return Err(LiosError::DataCorruption(format!(
            "staging root is not a regular directory: {}",
            staging_dir.display()
        )));
    }
    windows_final_path_key(&directory)
}

#[cfg(windows)]
pub(super) fn ensure_windows_opened_path_matches(
    file: &fs::File,
    opened_staging_path: &str,
    relative_path: &str,
) -> Result<()> {
    let opened_file_path = windows_final_path_key(file)?;
    let expected = format!(
        "{}\\{}",
        opened_staging_path.trim_end_matches('\\'),
        relative_path.replace('/', "\\")
    )
    .to_lowercase();
    if opened_file_path != expected {
        return Err(LiosError::DataCorruption(format!(
            "staging path resolved through a symlink or junction: {relative_path}"
        )));
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn windows_final_path_key(file: &fs::File) -> Result<String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED};

    let handle = HANDLE(file.as_raw_handle());
    let mut buffer = vec![0u16; 512];
    loop {
        let length =
            unsafe { GetFinalPathNameByHandleW(handle, &mut buffer, FILE_NAME_NORMALIZED) };
        if length == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let length = usize::try_from(length)
            .map_err(|_| LiosError::DataCorruption("opened path length overflowed".to_string()))?;
        if length < buffer.len() {
            return Ok(OsString::from_wide(&buffer[..length])
                .to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_lowercase());
        }
        buffer.resize(length.saturating_add(1), 0);
    }
}

pub(super) fn ensure_staging_descendants_safe(staging_dir: &Path, path: &Path) -> Result<()> {
    let relative = path
        .strip_prefix(staging_dir)
        .map_err(|_| LiosError::InvalidRelativePath(path.to_path_buf()))?;
    let root_metadata = fs::symlink_metadata(staging_dir)?;
    if is_link_or_junction(staging_dir, &root_metadata)? || !root_metadata.is_dir() {
        return Err(LiosError::DataCorruption(format!(
            "staging root is not a regular directory: {}",
            staging_dir.display()
        )));
    }
    let mut current = staging_dir.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(part) = component else {
            return Err(LiosError::InvalidRelativePath(path.to_path_buf()));
        };
        current.push(part);
        let metadata = fs::symlink_metadata(&current)?;
        if is_link_or_junction(&current, &metadata)? {
            return Err(LiosError::DataCorruption(format!(
                "staging path contains symlink or junction: {}",
                current.display()
            )));
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn classify_windows_reparse_tag(
    file_attributes: u32,
    query_tag: impl FnOnce() -> std::io::Result<u32>,
) -> std::io::Result<bool> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA0000003;
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000000C;

    if file_attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return Ok(false);
    }
    let tag = query_tag()?;
    Ok(matches!(
        tag,
        IO_REPARSE_TAG_MOUNT_POINT | IO_REPARSE_TAG_SYMLINK
    ))
}

#[cfg(windows)]
pub(super) fn query_windows_reparse_tag(path: &Path) -> std::io::Result<u32> {
    use std::os::windows::ffi::OsStrExt;

    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};

    let path = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe { FindFirstFileW(PCWSTR(path.as_ptr()), &mut data) }
        .map_err(|_| std::io::Error::last_os_error())?;
    unsafe { FindClose(handle) }.map_err(|_| std::io::Error::last_os_error())?;
    Ok(data.dwReserved0)
}

#[cfg(windows)]
pub(super) fn is_link_or_junction(path: &Path, metadata: &fs::Metadata) -> Result<bool> {
    use std::os::windows::fs::MetadataExt;

    classify_windows_reparse_tag(metadata.file_attributes(), || {
        query_windows_reparse_tag(path)
    })
    .map_err(Into::into)
}

#[cfg(not(windows))]
pub(super) fn is_link_or_junction(_path: &Path, metadata: &fs::Metadata) -> Result<bool> {
    Ok(metadata.file_type().is_symlink())
}
