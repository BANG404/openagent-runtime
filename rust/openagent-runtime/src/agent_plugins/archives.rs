//! archives ownership for installed Agent Plugins.

use super::*;

pub(super) fn copy_package(source: &Path, destination: &Path) -> Result<(), String> {
    let source = std::fs::canonicalize(source)
        .map_err(|error| format!("failed to resolve plugin source: {error}"))?;
    std::fs::create_dir_all(destination)
        .map_err(|error| format!("failed to create plugin staging directory: {error}"))?;
    for entry in WalkDir::new(&source)
        .follow_links(true)
        .into_iter()
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git")
    {
        let entry = entry.map_err(|error| format!("failed to inspect plugin package: {error}"))?;
        if entry.depth() == 0 {
            continue;
        }
        let resolved = std::fs::canonicalize(entry.path())
            .map_err(|error| format!("failed to resolve package path: {error}"))?;
        if !resolved.starts_with(&source) {
            return Err(format!(
                "package path escapes the plugin root: {}",
                entry.path().display()
            ));
        }
        let relative = entry
            .path()
            .strip_prefix(&source)
            .map_err(|_| "failed to derive package-relative path".to_string())?;
        let target = destination.join(relative);
        let metadata = std::fs::metadata(entry.path())
            .map_err(|error| format!("failed to inspect package path: {error}"))?;
        if metadata.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|error| format!("failed to create plugin directory: {error}"))?;
        } else if metadata.is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("failed to create plugin directory: {error}"))?;
            }
            std::fs::copy(entry.path(), &target)
                .map_err(|error| format!("failed to copy plugin file: {error}"))?;
        }
    }
    Ok(())
}

pub(super) fn archive_relative_path(path: &Path) -> Result<PathBuf, String> {
    // Archives are portable: reject Windows separators and drive/stream syntax
    // on every host before the host-specific Path parser interprets the name.
    if path.to_string_lossy().contains(['\\', ':']) {
        return Err(format!(
            "archive path escapes package root: {}",
            path.display()
        ));
    }
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(value) => relative.push(value),
            std::path::Component::CurDir => {}
            std::path::Component::Prefix(_)
            | std::path::Component::RootDir
            | std::path::Component::ParentDir => {
                return Err(format!(
                    "archive path escapes package root: {}",
                    path.display()
                ))
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err("archive contains an empty path".to_string());
    }
    Ok(relative)
}

pub(super) fn write_extracted_file(
    mut source: impl Read,
    target: &Path,
    extracted_bytes: &mut u64,
) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create extracted directory: {error}"))?;
    }
    let mut output = std::fs::File::create(target)
        .map_err(|error| format!("failed to create extracted file: {error}"))?;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = source
            .read(&mut buffer)
            .map_err(|error| format!("failed to read plugin archive: {error}"))?;
        if read == 0 {
            break;
        }
        *extracted_bytes = extracted_bytes.saturating_add(read as u64);
        if *extracted_bytes > MAX_PLUGIN_EXTRACTED_BYTES {
            return Err("plugin archive expands beyond the size limit".to_string());
        }
        std::io::Write::write_all(&mut output, &buffer[..read])
            .map_err(|error| format!("failed to write extracted plugin file: {error}"))?;
    }
    Ok(())
}

pub(super) fn extract_plugin_archive(
    bytes: &[u8],
    asset_name: &str,
    destination: &Path,
) -> Result<(), String> {
    let lower_name = asset_name.to_ascii_lowercase();
    std::fs::create_dir_all(destination)
        .map_err(|error| format!("failed to create plugin extraction directory: {error}"))?;
    let mut extracted_bytes = 0_u64;
    if lower_name.ends_with(".zip") {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
            .map_err(|error| format!("invalid plugin zip archive: {error}"))?;
        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|error| format!("failed to read plugin zip entry: {error}"))?;
            let relative = archive_relative_path(Path::new(entry.name()))?;
            let target = destination.join(relative);
            if entry.is_dir() {
                std::fs::create_dir_all(&target)
                    .map_err(|error| format!("failed to create extracted directory: {error}"))?;
                continue;
            }
            if entry.is_symlink()
                || entry
                    .unix_mode()
                    .is_some_and(|mode| mode & 0o170000 == 0o120000)
            {
                return Err("plugin archives cannot contain symbolic links".to_string());
            }
            write_extracted_file(&mut entry, &target, &mut extracted_bytes)?;
        }
        return Ok(());
    }
    if !(lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz")) {
        return Err("plugin update asset must be a .zip or .tar.gz archive".to_string());
    }
    let decoder = flate2::read::GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|error| format!("invalid plugin tar archive: {error}"))?;
    for entry_result in entries {
        let mut entry =
            entry_result.map_err(|error| format!("failed to read plugin tar entry: {error}"))?;
        let entry_type = entry.header().entry_type();
        // `git archive` — and so GitHub's source tarballs — opens every archive
        // with a `pax_global_header` member carrying the commit id, which makes
        // it the first member of a perfectly valid package. tar-rs consumes
        // local pax extensions and GNU long names itself, but hands global ones
        // to the caller, so this metadata member is dropped here instead of
        // being reported as an unsupported entry.
        if entry_type.is_pax_global_extensions() {
            continue;
        }
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err("plugin archives cannot contain links".to_string());
        }
        let relative = archive_relative_path(
            &entry
                .path()
                .map_err(|error| format!("invalid plugin tar path: {error}"))?,
        )?;
        let target = destination.join(relative);
        if entry_type.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|error| format!("failed to create extracted directory: {error}"))?;
        } else if entry_type.is_file() {
            write_extracted_file(&mut entry, &target, &mut extracted_bytes)?;
        } else {
            return Err("plugin archives may contain only files and directories".to_string());
        }
    }
    Ok(())
}

pub(super) fn find_extracted_package(root: &Path) -> Result<PathBuf, String> {
    let is_package = |path: &Path| {
        path.join("plugin.json").is_file() || path.join(".codex-plugin/plugin.json").is_file()
    };
    if is_package(root) {
        return Ok(root.to_path_buf());
    }
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(root)
        .map_err(|error| format!("failed to inspect extracted plugin: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("failed to inspect extracted plugin: {error}"))?;
        if entry
            .file_type()
            .map_err(|error| error.to_string())?
            .is_dir()
            && is_package(&entry.path())
        {
            candidates.push(entry.path());
        }
    }
    match candidates.as_slice() {
        [candidate] => Ok(candidate.clone()),
        [] => Err("plugin archive does not contain a plugin.json manifest".to_string()),
        _ => Err("plugin archive contains multiple plugin packages".to_string()),
    }
}
