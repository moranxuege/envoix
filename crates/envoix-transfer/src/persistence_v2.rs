//! Durable replacement of private Manifest v2 state files.

use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

pub(crate) async fn save_snapshot(destination: PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = destination.with_extension("tmp");
    write_temporary(&temporary, bytes).await?;
    replace_file(temporary, destination).await
}

// An interrupted write may have left a temporary file. Never truncate a
// linked file before checking the opened handle, even in private storage.
pub(crate) async fn write_temporary(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = match options.open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let (file, _) = crate::local_file::open_private(path, false).await?;
            file.set_len(0).await?;
            file
        }
        Err(error) => return Err(error),
    };
    file.write_all(bytes).await?;
    file.flush().await?;
    file.sync_all().await
}

async fn replace_file(source: PathBuf, destination: PathBuf) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(move || replace_file_windows(&source, &destination))
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))??;
    }
    #[cfg(not(windows))]
    {
        tokio::fs::rename(&source, &destination).await?;
        sync_parent_directory(destination).await?;
    }
    Ok(())
}

#[cfg(not(windows))]
async fn sync_parent_directory(path: PathBuf) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || {
        let parent = path
            .parent()
            .ok_or_else(|| std::io::Error::other("state path has no parent directory"))?;
        std::fs::File::open(parent)?.sync_all()
    })
    .await
    .map_err(|error| std::io::Error::other(error.to_string()))?
}

#[cfg(windows)]
fn replace_file_windows(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;

    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    let source_wide = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination_wide = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    // SAFETY: both path buffers are live, NUL-terminated UTF-16 strings. The
    // flags request an atomic same-directory replacement and durable metadata
    // flush; no Rust-owned memory is exposed for mutation.
    let moved = unsafe {
        MoveFileExW(
            source_wide.as_ptr(),
            destination_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}
