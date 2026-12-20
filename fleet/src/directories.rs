use core::cfg_select;
use sha2::{Digest as _, Sha256};
use std::{
    fs::{self, DirBuilder},
    io,
    path::{Path, PathBuf},
};

/// Creates and returns the config directory.
pub fn create_config_dir() -> io::Result<PathBuf> {
    if let Some(root) = root_dir()? {
        return create_dir(root.join("config"));
    }

    let path = cfg_select! {
        windows => windows_dir(&windows_sys::Win32::UI::Shell::FOLDERID_RoamingAppData),
        target_os = "macos" => home_dir().map(|path| path.join("Library/Application Support")),
        unix => match std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
            Some(path) if path.is_absolute() => Ok(path),
            _ => home_dir().map(|path| path.join(".config")),
        },
        _ => Err::<PathBuf, _>(io::Error::new(io::ErrorKind::Unsupported, "config directory is unavailable")),
    }?;

    create_dir(path.join("fleet"))
}

/// Creates and returns the data directory.
pub fn create_data_dir() -> io::Result<PathBuf> {
    if let Some(root) = root_dir()? {
        return create_dir(root.join("data"));
    }

    let path = cfg_select! {
        windows => windows_dir(&windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData),
        target_os = "macos" => home_dir().map(|path| path.join("Library/Application Support")),
        unix => match std::env::var_os("XDG_DATA_HOME").map(PathBuf::from) {
            Some(path) if path.is_absolute() => Ok(path),
            _ => home_dir().map(|path| path.join(".local/share")),
        },
        _ => Err::<PathBuf, _>(io::Error::new(io::ErrorKind::Unsupported, "data directory is unavailable")),
    }?;

    create_dir(path.join("fleet"))
}

/// Creates and returns the cache directory.
pub fn create_cache_dir() -> io::Result<PathBuf> {
    if let Some(root) = root_dir()? {
        return create_dir(root.join("cache"));
    }

    let path = cfg_select! {
        windows => windows_dir(&windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData)
            .map(|path| path.join("fleet/cache")),
        target_os = "macos" => home_dir().map(|path| path.join("Library/Caches/fleet")),
        unix => match std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from) {
            Some(path) if path.is_absolute() => Ok(path.join("fleet")),
            _ => home_dir().map(|path| path.join(".cache/fleet")),
        },
        _ => Err::<PathBuf, _>(io::Error::new(io::ErrorKind::Unsupported, "cache directory is unavailable")),
    }?;

    create_dir(path)
}

/// Clears temporary recordings left by this store after acquiring its exclusive lock.
pub fn reset_media_cache(cache: &Path, data: &Path) -> PathBuf {
    let key = Sha256::digest(data.as_os_str().as_encoded_bytes());
    let directory = cache.join("media").join(format!("{key:x}"));
    if let Err(error) = fs::remove_dir_all(&directory)
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!(
            "Could not clear media cache {}: {error}",
            directory.display()
        );
    }
    directory
}

fn root_dir() -> io::Result<Option<PathBuf>> {
    let Some(path) = std::env::var_os("FLEET_DIR").map(PathBuf::from) else {
        return Ok(None);
    };

    if path.is_absolute() {
        Ok(Some(path))
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "FLEET_DIR must be an absolute path",
        ))
    }
}

fn create_dir(path: PathBuf) -> io::Result<PathBuf> {
    let mut directory = DirBuilder::new();
    directory.recursive(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;

        directory.mode(0o700);
    }

    directory.create(&path)?;

    Ok(path)
}

#[cfg(unix)]
fn home_dir() -> io::Result<PathBuf> {
    std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "home directory is unavailable"))
}

#[cfg(windows)]
fn windows_dir(folder_id: &windows_sys::core::GUID) -> io::Result<PathBuf> {
    use core::{ptr, slice};
    use std::{ffi::OsString, os::windows::ffi::OsStringExt as _};
    use windows_sys::Win32::{
        Globalization::lstrlenW, System::Com::CoTaskMemFree, UI::Shell::SHGetKnownFolderPath,
    };

    let mut path = ptr::null_mut();

    // SAFETY: The folder ID and output pointer are valid. A null token selects the current user.
    let result = unsafe { SHGetKnownFolderPath(folder_id, 0, ptr::null_mut(), &mut path) };

    let result = if result < 0 {
        Err(io::Error::other(format!(
            "could not locate directory: HRESULT {result:#010x}",
        )))
    } else {
        // SAFETY: A successful call returns a null-terminated UTF-16 string.
        let length = unsafe { lstrlenW(path) };
        let length = usize::try_from(length).expect("path length is nonnegative");

        // SAFETY: The allocation contains at least length UTF-16 code units.
        let path = unsafe { slice::from_raw_parts(path, length) };

        Ok(PathBuf::from(OsString::from_wide(path)))
    };

    // SAFETY: The API allocates with the COM allocator. Freeing a null pointer is valid.
    unsafe { CoTaskMemFree(path.cast()) };

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_removes_only_recordings_for_the_open_store() {
        let cache = std::env::temp_dir().join(format!("fleet-media-cache-{}", std::process::id()));
        fs::create_dir(&cache).unwrap();
        let first = reset_media_cache(&cache, Path::new("first"));
        let second = reset_media_cache(&cache, Path::new("second"));
        for directory in [&first, &second] {
            fs::create_dir_all(directory).unwrap();
            fs::write(directory.join("recording"), b"video").unwrap();
        }

        reset_media_cache(&cache, Path::new("first"));
        assert!(!first.exists());
        assert!(second.join("recording").exists());
        fs::remove_dir_all(cache).unwrap();
    }
}
