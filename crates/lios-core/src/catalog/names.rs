use super::*;

pub(super) fn sort_name_key(name: &str) -> (String, String, u32) {
    let path = Path::new(name);
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(windows_name_key)
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(windows_name_key)
        .unwrap_or_else(|| windows_name_key(name));
    if let Some((base, suffix)) = stem.rsplit_once(" (") {
        if let Some(number) = suffix
            .strip_suffix(')')
            .and_then(|number| number.parse::<u32>().ok())
        {
            return (base.to_string(), extension, number);
        }
    }
    (stem, extension, 0)
}

pub(super) fn windows_name_key(name: &str) -> String {
    name.to_lowercase()
}

pub(super) fn windows_names_equal(left: &str, right: &str) -> bool {
    windows_name_key(left) == windows_name_key(right)
}

pub(super) fn normalize_name(name: &str) -> Result<String> {
    if !is_portable_logical_name(name) {
        return Err(LiosError::Unsupported("invalid item name".to_string()));
    }
    Ok(name.to_string())
}

pub(super) fn is_portable_logical_name(name: &str) -> bool {
    !(name.is_empty()
        || name.trim().is_empty()
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|character| character <= '\u{1f}' || "/\\:*?\"<>|".contains(character))
        || name.ends_with(' ')
        || name.ends_with('.')
        || is_windows_reserved_name(name))
}

pub(super) fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|number| {
                matches!(number, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
            })
}

pub(super) fn available_name(existing: &[&str], name: &str) -> String {
    let existing = existing
        .iter()
        .map(|name| windows_name_key(name))
        .collect::<HashSet<_>>();
    if !existing.contains(&windows_name_key(name)) {
        return name.to_string();
    }
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name);
    let extension = path.extension().and_then(|extension| extension.to_str());
    for index in 1.. {
        let candidate = match extension {
            Some(extension) => format!("{stem} ({index}).{extension}"),
            None => format!("{stem} ({index})"),
        };
        if !existing.contains(&windows_name_key(&candidate)) {
            return candidate;
        }
    }
    unreachable!()
}

pub(super) fn validate_remote_object_path(path: &str) -> Result<()> {
    let relative = Path::new(path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(LiosError::Unsupported(format!(
            "invalid remote object path in catalog: {path}"
        )));
    }
    Ok(())
}
