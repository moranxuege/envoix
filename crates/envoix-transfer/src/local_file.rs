//! Open local transfer files without following links or truncating a path
//! before checking the actual file handle. Private data needs a single link.
use envoix_protocol::manifest_v2::ContentDigestV2;
use std::fs::Metadata;
use std::io;
use std::path::Path;
use tokio::fs;
use tokio::io::{AsyncRead, AsyncReadExt};

pub(crate) const HASH_READ_BUFFER_BYTES: usize = 1024 * 1024;

/// Hash exactly the declared bytes and check EOF with a single byte. An
/// appending writer must never keep a preflight or a reuse check running.
pub(crate) async fn hash_exact(
    reader: &mut (impl AsyncRead + Unpin),
    size: u64,
) -> io::Result<Option<ContentDigestV2>> {
    let mut bounded = reader.take(size);
    let mut buffer = vec![0; size.min(HASH_READ_BUFFER_BYTES as u64) as usize];
    let mut hasher = blake3::Hasher::new();
    while bounded.limit() != 0 {
        let read = bounded.read(&mut buffer).await?;
        if read == 0 {
            return Ok(None);
        }
        hasher.update(&buffer[..read]);
    }
    if bounded.into_inner().read(&mut [0]).await? != 0 {
        return Ok(None);
    }
    Ok(Some(ContentDigestV2(*hasher.finalize().as_bytes())))
}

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
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(create).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    open(path, options, true).await
}

pub(crate) async fn open_private_append(path: &Path) -> io::Result<fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.append(true);
    open(path, options, true).await.map(|(file, _)| file)
}

pub(crate) async fn open_read_only(path: &Path, private: bool) -> io::Result<(fs::File, Metadata)> {
    open(path, std::fs::OpenOptions::new(), private).await
}

async fn open(
    path: &Path,
    options: std::fs::OpenOptions,
    private: bool,
) -> io::Result<(fs::File, Metadata)> {
    let path = path.to_owned();
    // Opening the descriptor and checking its metadata are one filesystem
    // operation from the async caller's perspective.
    let (file, metadata) =
        tokio::task::spawn_blocking(move || open_checked(&path, options, private))
            .await
            .map_err(io::Error::other)??;
    Ok((fs::File::from_std(file), metadata))
}

pub(crate) fn open_checked(
    path: &Path,
    mut options: std::fs::OpenOptions,
    private: bool,
) -> io::Result<(std::fs::File, Metadata)> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt as _;
    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt as _;
    options.read(true);
    #[cfg(unix)]
    options
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32);
    #[cfg(windows)]
    options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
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
    checked_windows_file_key(&file, private)?;
    Ok((file, metadata))
}

/// Volume serial and both halves of the file index from the checked handle.
#[cfg(windows)]
pub(crate) fn checked_windows_file_key(
    file: &impl std::os::windows::io::AsRawHandle,
    private: bool,
) -> io::Result<(u32, u32, u32)> {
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
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}
