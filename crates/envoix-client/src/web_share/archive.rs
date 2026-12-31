//! The HTTP body drives the producer. Closing a slow connection or stopping
//! the share drops the current file and the bounded pipe together.
use super::*;
use async_zip::{Compression, ZipEntryBuilder, base::write::ZipFileWriter};
use envoix_protocol::manifest_v2::{
    MAX_MANIFEST_V2_COMPONENT_BYTES, MAX_MANIFEST_V2_PATH_DEPTH, ManifestV2,
};
use futures_util::{future, io::AsyncWriteExt};
use tokio::io::{BufWriter, DuplexStream};
use tokio_util::{compat::TokioAsyncWriteCompatExt, io::ReaderStream};

pub(super) const ARCHIVE_PATH: &str = "/all.zip";
const DIRECTORY_MODE: u16 = 0o040755;
const FILE_MODE: u16 = 0o100644;

// Prefer classic ZIP when even the longest legal paths would fit. Each UTF-8
// name appears twice. Reserve space for both headers, descriptor and trailer.
fn fits_classic_zip(manifest: &ManifestV2) -> bool {
    const MAX_NAME: usize = MAX_MANIFEST_V2_PATH_DEPTH * (MAX_MANIFEST_V2_COMPONENT_BYTES + 1);
    const MAX_OVERHEAD: u64 = (MAX_NAME * 2 + 256) as u64;
    let count = manifest.entries.len() as u64;
    count < u16::MAX as u64
        && manifest
            .totals
            .total_plaintext_bytes
            .saturating_add(count * MAX_OVERHEAD)
            < u32::MAX as u64
}

impl ShareState {
    pub(super) fn archive_response(self: &Arc<Self>, head: bool) -> Response<Body> {
        let content = if head {
            body(Bytes::new())
        } else {
            let (writer, reader) = tokio::io::duplex(STREAM_CHUNK);
            let produce = stream::once(self.clone().write_archive(writer)).map_ok(|()| None);
            let chunks = ReaderStream::with_capacity(reader, STREAM_CHUNK).map_ok(Some);
            let frames = stream::select(produce, chunks)
                .try_filter_map(future::ok)
                .map_ok(Frame::data);
            StreamBody::new(frames).boxed_unsync()
        };
        Response::builder()
            .header(header::CONTENT_TYPE, "application/zip")
            .header(header::CONTENT_DISPOSITION, attachment("Envoix.zip"))
            .header(header::ACCEPT_RANGES, "none")
            .body(content)
            .expect("fixed archive headers")
    }

    async fn write_archive(self: Arc<Self>, writer: DuplexStream) -> io::Result<()> {
        let manifest = self.job.manifest().expect("sealed selection");
        let mut zip = ZipFileWriter::new(BufWriter::new(writer).compat_write());
        if fits_classic_zip(manifest) {
            zip = zip.force_no_zip64();
        }
        for entry in &manifest.entries {
            // Only follow the sealed parent ids. Never walk a live directory
            // again or use a provider's absolute path as an archive name.
            let mut names = Vec::new();
            let mut current = Some(entry.entry_id);
            while let Some(id) = current {
                names.push(self.archive_names[id as usize].as_str());
                current = manifest.entries[id as usize].parent_entry_id;
            }
            names.reverse();
            let mut name = names.join("/");
            if entry.kind == ManifestEntryKindV2::Directory {
                name.push('/');
                let dir = ZipEntryBuilder::new(name.into(), Compression::Stored)
                    .unix_permissions(DIRECTORY_MODE);
                zip.write_entry_whole(dir, &[])
                    .await
                    .map_err(io::Error::other)?;
                continue;
            }
            let length = entry.plaintext_size;
            let mut chunks = self.open_chunks(entry.entry_id, 0..length).await?;
            let builder = ZipEntryBuilder::new(name.into(), Compression::Stored)
                .size(length, length)
                .unix_permissions(FILE_MODE);
            let mut file = zip
                .write_entry_stream(builder)
                .await
                .map_err(io::Error::other)?;
            while let Some(chunk) = chunks.try_next().await? {
                file.write_all(&chunk).await?;
            }
            file.close().await.map_err(io::Error::other)?;
        }
        zip.close().await.map_err(io::Error::other)?.flush().await
    }
}
