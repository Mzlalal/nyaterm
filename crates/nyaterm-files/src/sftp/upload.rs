//! Direct uploads retain one verified handle through writing and metadata restoration.

use super::upload_metadata::finish_upload_metadata;
use super::upload_runtime::{
    UploadRetryUnsafe, UploadRuntime, classify_create_failure, confirmed_failure,
};
use super::upload_source::UploadReader;
use super::{
    SftpPathCodec, SftpTransferControl, await_sftp_request, await_sftp_request_with_deadline,
    sftp_error_category, sftp_timestamp_secs, sftp_upload_buffer_size,
};
use crate::sftp_transfer_types::{SftpTransferOptions, SftpTransferProgress};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

/// Records the upload phase and queued byte count without logging paths or server text.
fn upload_failure(
    stage: &'static str,
    bytes_queued: u64,
    total_bytes: Option<u64>,
    error: anyhow::Error,
) -> anyhow::Error {
    let category = sftp_error_category(&error);
    if category == "cancelled" {
        return error;
    }
    tracing::warn!(
        stage,
        category,
        bytes_queued,
        total_bytes,
        "SFTP upload request failed"
    );
    error.context(format!("SFTP upload failed during {stage} ({category})"))
}

#[expect(clippy::too_many_arguments)]
pub(super) async fn upload_local_file<F>(
    sftp: &SftpSession,
    codec: &SftpPathCodec,
    local_path: &Path,
    remote_path: &str,
    control: &SftpTransferControl,
    options: &SftpTransferOptions,
    runtime: &UploadRuntime,
    progress: &mut F,
) -> anyhow::Result<u64>
where
    F: FnMut(SftpTransferProgress) + Send,
{
    upload_local_file_bytes(
        sftp,
        codec.encode_path(remote_path)?,
        local_path,
        remote_path,
        control,
        options,
        runtime,
        progress,
    )
    .await
}

#[expect(clippy::too_many_arguments)]
pub(super) async fn upload_local_file_bytes<F>(
    sftp: &SftpSession,
    raw_path: Vec<u8>,
    local_path: &Path,
    remote_path: &str,
    control: &SftpTransferControl,
    options: &SftpTransferOptions,
    runtime: &UploadRuntime,
    progress: &mut F,
) -> anyhow::Result<u64>
where
    F: FnMut(SftpTransferProgress) + Send,
{
    control.wait_if_paused().await?;
    let local = tokio::fs::File::open(local_path).await?;
    let metadata = local.metadata().await.ok();
    let mut reader = UploadReader {
        file: local,
        metadata,
    };
    upload_reader_bytes(
        sftp,
        raw_path,
        local_path,
        remote_path,
        control,
        options,
        runtime,
        &mut reader,
        progress,
    )
    .await
}

#[expect(clippy::too_many_arguments)]
/// Uploads through a verified handle and preserves the first failure across checkpoint cleanup.
pub(super) async fn upload_reader_bytes<F>(
    sftp: &SftpSession,
    raw_path: Vec<u8>,
    local_path: &Path,
    remote_path: &str,
    control: &SftpTransferControl,
    options: &SftpTransferOptions,
    runtime: &UploadRuntime,
    reader: &mut UploadReader,
    progress: &mut F,
) -> anyhow::Result<u64>
where
    F: FnMut(SftpTransferProgress) + Send,
{
    control.wait_if_paused().await?;
    // A retry rewinds the original handle, never reopens the source pathname.
    reader.file.rewind().await?;
    let local = &mut reader.file;
    let local_metadata = &reader.metadata;
    let total_bytes = local_metadata.as_ref().map(|metadata| metadata.len());
    let before = runtime.begin_file(sftp, &raw_path, control).await?;
    let flags = if before.is_none() {
        OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE
    } else {
        OpenFlags::WRITE
    };
    let mut remote = match await_sftp_request(
        control,
        sftp.open_with_flags_and_attributes_bytes(
            raw_path.clone(),
            flags,
            FileAttributes {
                // Windows OpenSSH can map creation modes to ACLs, but its
                // subsequent chmod only toggles the read-only attribute.
                permissions: before
                    .is_none()
                    .then_some(options.default_file_mode)
                    .flatten(),
                ..FileAttributes::empty()
            },
        ),
    )
    .await
    {
        Ok(remote) => remote,
        Err(error) if before.is_none() => {
            return Err(classify_create_failure(sftp, &raw_path, control, error).await);
        }
        Err(error) => return Err(error),
    };
    let (opened, original) = runtime
        .verify_handle(sftp, &remote, &raw_path, before.as_ref(), control)
        .await
        .map_err(|error| upload_failure("open verification", 0, total_bytes, error))?;
    let mut uncertain = false;
    let mut drained = false;
    let mut bytes = 0_u64;
    // A high-level write can wait for several packets or for SSH queue progress.
    let write_deadline = Duration::from_secs(u64::from(options.upload_timeout_secs()) + 60);
    let result = async {
        if before.is_some() {
            let truncated = await_sftp_request(
                control,
                remote.set_metadata(FileAttributes {
                    size: Some(0),
                    ..FileAttributes::empty()
                }),
            )
            .await;
            uncertain = truncated
                .as_ref()
                .err()
                .is_some_and(|error| !confirmed_failure(error));
            truncated.map_err(|error| upload_failure("truncate", bytes, total_bytes, error))?;
        }
        let mut buffer = vec![0_u8; sftp_upload_buffer_size(options)];
        progress(SftpTransferProgress {
            phase: None,
            remote_path: remote_path.to_string(),
            local_path: local_path.to_path_buf(),
            bytes_transferred: bytes,
            total_bytes,
            item_count_completed: None,
            item_count_total: None,
        });
        loop {
            control.wait_if_paused().await?;
            let read = local.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            let written = await_sftp_request_with_deadline(
                control,
                write_deadline,
                remote.write_all(&buffer[..read]),
            )
            .await;
            uncertain = written
                .as_ref()
                .err()
                .is_some_and(|error| !confirmed_failure(error));
            written.map_err(|error| upload_failure("write", bytes, total_bytes, error))?;
            control.wait_if_paused().await?;
            bytes += read as u64;
            progress(SftpTransferProgress {
                phase: None,
                remote_path: remote_path.to_string(),
                local_path: local_path.to_path_buf(),
                bytes_transferred: bytes,
                total_bytes,
                item_count_completed: None,
                item_count_total: None,
            });
        }
        let flushed =
            await_sftp_request_with_deadline(control, write_deadline, remote.flush()).await;
        uncertain = flushed
            .as_ref()
            .err()
            .is_some_and(|error| !confirmed_failure(error));
        flushed.map_err(|error| upload_failure("flush", bytes, total_bytes, error))?;
        drained = true;
        let metadata = finish_upload_metadata(
            &remote,
            original.as_ref(),
            options.default_file_mode,
            control,
        )
        .await;
        uncertain = metadata
            .as_ref()
            .err()
            .is_some_and(|error| !confirmed_failure(error));
        metadata.map_err(|error| upload_failure("permissions", bytes, total_bytes, error))?;
        if options.preserve_timestamps
            && let Some(metadata) = local_metadata.as_ref()
            && let Some(mtime) = metadata.modified().ok().and_then(sftp_timestamp_secs)
        {
            let atime = metadata
                .accessed()
                .ok()
                .and_then(sftp_timestamp_secs)
                .unwrap_or(mtime);
            // Preserve the existing best-effort timestamp behavior, but an
            // unconfirmed request may not produce a retry checkpoint.
            let preserved = await_sftp_request(
                control,
                remote.set_metadata(FileAttributes {
                    atime: Some(atime),
                    mtime: Some(mtime),
                    ..FileAttributes::empty()
                }),
            )
            .await;
            uncertain = preserved
                .as_ref()
                .err()
                .is_some_and(|error| !confirmed_failure(error));
            if uncertain {
                preserved
                    .map_err(|error| upload_failure("timestamps", bytes, total_bytes, error))?;
            }
        }
        Ok::<_, anyhow::Error>(bytes)
    }
    .await;

    if uncertain || control.is_cancelled() {
        runtime.block();
        return result.and_then(|_| Err(UploadRetryUnsafe.into()));
    }
    // A failed WRITE consumes one ACK. Drain the remaining bounded window; a
    // timeout is permanently unsafe even if a later request could succeed.
    if !drained {
        for _ in 0..=64 {
            match await_sftp_request_with_deadline(control, write_deadline, remote.flush()).await {
                Ok(()) => {
                    drained = true;
                    break;
                }
                Err(error) if confirmed_failure(&error) => {}
                Err(_) => break,
            }
        }
    }
    if !drained {
        runtime.block();
        return result.and_then(|_| Err(UploadRetryUnsafe.into()));
    }
    let checkpoint = runtime
        .file_checkpoint(sftp, &remote, &raw_path, &opened, control)
        .await;
    let closed = await_sftp_request(control, remote.shutdown()).await;
    let verified = checkpoint
        .map_err(|error| upload_failure("checkpoint verification", bytes, total_bytes, error))
        .and_then(|checkpoint| {
            closed
                .map(|()| checkpoint)
                .map_err(|error| upload_failure("close", bytes, total_bytes, error))
        });
    match verified {
        Ok(checkpoint) => runtime.finish_file(&raw_path, checkpoint),
        Err(error) => {
            runtime.block();
            return result.and(Err(error));
        }
    }
    result
}
