//! Open local transfer files without following links or truncating a path
//! before checking the actual file handle. Private data needs a single link.
use std::fs::Metadata;
use std::io;
use std::path::Path;
use tokio::fs;

/// Bind the local file version to a path fingerprint or disposable subtree
/// cache key. Neither includes a handle or inode in the wire manifest.
pub(crate) fn bind_object_revision(hash: &mut blake3::Hasher, metadata: &Metadata) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        hash.update(&metadata.dev().to_le_bytes())
            .update(&metadata.ino().to_le_bytes())
            .update(&metadata.ctime().to_le_bytes())
            .update(&metadata.ctime_nsec().to_le_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        hash.update(&metadata.creation_time().to_le_bytes());
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (hash, metadata);
}

pub(crate) async fn open_private(path: &Path, create: bool) -> io::Result<(fs::File, Metadata)> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(create).truncate(false);
    #[cfg(unix)]
    options.mode(0o600);
    open(path, options, true).await
}

pub(crate) async fn open_private_append(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.append(true);
    open(path, options, true).await.map(|(file, _)| file)
}

pub(crate) async fn open_read_only(path: &Path, private: bool) -> io::Result<(fs::File, Metadata)> {
    open(path, fs::OpenOptions::new(), private).await
}

async fn open(
    path: &Path,
    mut options: fs::OpenOptions,
    private: bool,
) -> io::Result<(fs::File, Metadata)> {
    options.read(true);
    #[cfg(unix)]
    options
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32);
    #[cfg(windows)]
    options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path).await?;
    let metadata = file.metadata().await?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected regular transfer file",
        ));
    }
    #[cfg(unix)]
    if private && std::os::unix::fs::MetadataExt::nlink(&metadata) != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected link to private transfer file",
        ));
    }
    #[cfg(windows)]
    check_windows_file(&file, private)?;
    Ok((file, metadata))
}

#[cfg(windows)]
fn check_windows_file(file: &fs::File, private: bool) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: stable std does not expose link count on Windows. The
    // file owns this handle and the API initializes info on success.
    let info = unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        info.assume_init()
    };
    if (private && info.nNumberOfLinks != 1)
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid link in transfer file",
        ));
    }
    Ok(())
}
