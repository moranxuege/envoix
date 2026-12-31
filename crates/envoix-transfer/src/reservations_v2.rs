//! Exclusive root-name reservations. Keep incomplete batches on the blocking
//! worker so a canceled or failed plan cannot strand the earlier names.
use super::{
    DestinationPlanErrorV2 as Error, DestinationRequestV2, JobIdV2, ManifestEntryKindV2,
    ManifestV2, RootPlanV2, allocate_in_memory_name, encode_job_id, name_equivalence_key,
    provider_safe_component,
};
use crate::local_file::open_checked;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub(super) fn marker(directory: &Path, name: &str) -> PathBuf {
    let key = name_equivalence_key(name);
    let hash = blake3::hash(key.as_bytes()).to_hex();
    directory.join(format!("{hash}.reservation"))
}

pub(super) async fn reserve(
    target: PathBuf,
    manifest: &ManifestV2,
    planned: Option<Vec<RootPlanV2>>,
) -> Result<(Vec<RootPlanV2>, Vec<PathBuf>), Error> {
    let job_id = manifest.job_id;
    let exact = planned.is_some();
    let roots = planned.unwrap_or_else(|| {
        manifest
            .roots
            .iter()
            .map(|root| RootPlanV2 {
                root_id: root.root_id,
                planned_name: provider_safe_component(&root.requested_name),
            })
            .collect()
    });
    let files = manifest
        .roots
        .iter()
        .map(|root| {
            manifest.entries[root.root_entry_id as usize].kind == ManifestEntryKindV2::RegularFile
        })
        .collect::<Vec<_>>();
    let (roots, mut markers) = tokio::task::spawn_blocking(move || {
        let dir = target.join(super::RESERVATIONS_DIR);
        let mut occupied = HashMap::new();
        for entry in fs::read_dir(target)? {
            if let Some(name) = entry?.file_name().to_str() {
                occupied.insert(name_equivalence_key(name), [1; 2]);
            }
        }

        let mut markers = PendingMarkers {
            owner: encode_job_id(job_id),
            paths: Vec::with_capacity(roots.len()),
        };
        let mut pending = Vec::with_capacity(MAX_OPEN_MARKERS);
        let mut roots = roots;
        for (root, file) in roots.iter_mut().zip(files) {
            if DestinationRequestV2::reserved_name(&root.planned_name) {
                occupied.insert(name_equivalence_key(&root.planned_name), [1; 2]);
            }
            loop {
                let name = allocate_in_memory_name(
                    &root.planned_name,
                    file,
                    &mut occupied,
                    name_equivalence_key,
                )?;
                if exact && name != root.planned_name {
                    return Err(Error::DestinationContended);
                }
                let path = marker(&dir, &name);
                match markers.claim(path, root.root_id) {
                    Ok(handle) => {
                        pending.push(handle);
                        if pending.len() == MAX_OPEN_MARKERS {
                            sync_markers(&pending)?;
                            pending.clear();
                        }
                        root.planned_name = name;
                        break;
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        if exact {
                            return Err(Error::DestinationContended);
                        }
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }
        sync_markers(&pending)?;
        Ok::<_, Error>((roots, markers))
    })
    .await
    .map_err(io::Error::other)??;
    Ok((roots, std::mem::take(&mut markers.paths)))
}

// Keep allocation ordered, but allow the filesystem to coalesce a bounded
// number of simultaneous syncs. Every marker must be durable before Accept.
pub(super) const MAX_OPEN_MARKERS: usize = 16;
const MAX_SYNC_WORKERS: usize = 4;

fn sync_markers(files: &[fs::File]) -> io::Result<()> {
    let sync = |group: &[fs::File]| group.iter().try_for_each(fs::File::sync_all);
    if files.len() < 2 {
        return sync(files);
    }
    std::thread::scope(|scope| {
        let mut groups = files.chunks(files.len().div_ceil(MAX_SYNC_WORKERS));
        let first = groups.next().expect("at least two markers");
        let mut workers = Vec::new();
        for group in groups {
            match std::thread::Builder::new().spawn_scoped(scope, move || sync(group)) {
                Ok(worker) => workers.push(worker),
                // Limited worker capacity must not block a valid receive.
                Err(_) => sync(group)?,
            }
        }
        sync(first)?;
        for worker in workers {
            worker
                .join()
                .map_err(|_| io::Error::other("reservation sync worker failed"))??;
        }
        Ok(())
    })
}

struct PendingMarkers {
    owner: String,
    paths: Vec<PathBuf>,
}

impl PendingMarkers {
    fn claim(&mut self, path: PathBuf, root_id: u32) -> io::Result<fs::File> {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        let contents = format!("{}:{root_id}", self.owner);
        if let Err(error) = file.write_all(contents.as_bytes()) {
            drop(file);
            if let Err(cleanup) = fs::remove_file(&path) {
                tracing::warn!(kind = ?cleanup.kind(), "incomplete reservation cleanup failed");
            }
            return Err(error);
        }
        self.paths.push(path);
        Ok(file)
    }
}

impl Drop for PendingMarkers {
    fn drop(&mut self) {
        if let Err(error) = release_owned(&self.paths, &self.owner) {
            tracing::warn!(kind = ?error.kind(), "reservation rollback incomplete");
        }
    }
}

fn owned(path: &Path, job: &str, root_id: u32) -> io::Result<bool> {
    let (mut file, metadata) = match open_checked(path, OpenOptions::new(), true) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    let expected = format!("{job}:{root_id}");
    if metadata.len() != expected.len() as u64 {
        return Ok(false);
    }
    let mut actual = vec![0; expected.len()];
    file.read_exact(&mut actual)?;
    Ok(actual == expected.as_bytes())
}

fn release_owned(paths: &[PathBuf], owner: &str) -> io::Result<()> {
    let mut first_error = None;
    for (id, path) in paths.iter().enumerate() {
        let result = owned(path, owner, id as u32)
            .and_then(|owned| if owned { fs::remove_file(path) } else { Ok(()) });
        if let Err(error) = result
            && error.kind() != io::ErrorKind::NotFound
        {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

pub(super) async fn release(paths: Vec<PathBuf>, job: JobIdV2) -> io::Result<()> {
    tokio::task::spawn_blocking(move || release_owned(&paths, &encode_job_id(job)))
        .await
        .map_err(io::Error::other)?
}

pub(super) async fn check(path: PathBuf, job: JobIdV2, root_id: u32) -> Result<(), Error> {
    let matches = tokio::task::spawn_blocking(move || owned(&path, &encode_job_id(job), root_id))
        .await
        .map_err(io::Error::other)??;
    if !matches {
        return Err(Error::ReservationLost);
    }
    Ok(())
}
