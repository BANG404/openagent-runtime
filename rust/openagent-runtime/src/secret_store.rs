//! Atomic user-private persistence. Windows uses user-bound DPAPI; Unix files
//! are created with mode 0600 before bytes are written, in a 0700 directory.
use std::io::Write;
use std::path::Path;

const PREFIX: &[u8] = b"OPENAGENT-DPAPI-1\n";

pub(crate) fn read(path: &Path) -> Result<Option<Vec<u8>>, String> {
    reject_link(path)?;
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Private state is unreadable".into()),
    };
    if let Some(_ciphertext) = bytes.strip_prefix(PREFIX) {
        #[cfg(windows)]
        return protect(_ciphertext, false).map(Some);
        #[cfg(not(windows))]
        return Err("Windows-protected state must be opened by its original Windows user".into());
    }
    // Existing OAuth stores contain JSON. Callers retain that supported shape;
    // their next write upgrades protection atomically.
    Ok(Some(bytes))
}

pub(crate) fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    reject_link(path)?;
    let directory = path.parent().ok_or("Private state has no directory")?;
    std::fs::create_dir_all(directory).map_err(|_| "Cannot create private state directory")?;
    reject_link(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| "Cannot restrict private state directory")?;
    }
    #[cfg(windows)]
    let bytes = [PREFIX, protect(bytes, true)?.as_slice()].concat();
    let mut temporary =
        tempfile::NamedTempFile::new_in(directory).map_err(|_| "Cannot stage private state")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|_| "Cannot restrict private state file")?;
    }
    temporary
        .write_all(&bytes)
        .map_err(|_| "Cannot write private state")?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|_| "Cannot synchronize private state")?;
    temporary
        .persist(path)
        .map_err(|_| "Cannot activate private state")?;
    Ok(())
}

pub(crate) fn reject_link(path: &Path) -> Result<(), String> {
    for component in path.ancestors() {
        match std::fs::symlink_metadata(component) {
            Ok(metadata) if is_link(&metadata) => {
                return Err("Private state cannot traverse a filesystem link".into())
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("Cannot inspect private state path".into()),
        }
    }
    Ok(())
}
fn is_link(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

#[cfg(windows)]
fn protect(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes
            .len()
            .try_into()
            .map_err(|_| "Private state is too large")?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // The input remains alive throughout the call; DPAPI owns output until
    // LocalFree. UI and machine-wide protection are deliberately disabled.
    let success = unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if success == 0 {
        return Err("Windows user protection failed for private state".into());
    }
    let result =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        windows_sys::Win32::Foundation::LocalFree(output.pbData.cast());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_state_round_trip_and_atomic_replacement() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("private/state.json");
        write(&path, b"first-secret").unwrap();
        assert_eq!(read(&path).unwrap().unwrap(), b"first-secret");
        write(&path, b"replacement-secret").unwrap();
        assert_eq!(read(&path).unwrap().unwrap(), b"replacement-secret");
        #[cfg(windows)]
        assert!(!std::fs::read(path)
            .unwrap()
            .windows(6)
            .any(|part| part == b"secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
