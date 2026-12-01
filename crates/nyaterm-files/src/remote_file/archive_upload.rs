use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flate2::{Compression, write::GzEncoder};
use nyaterm_transport::ssh_execution::run_ssh_command;

use super::{RemoteFileBackendKind, RemoteFileService, shell_quote};
use crate::sftp::SftpTransferControl;
use crate::sftp_transfer_types::{
    FileTransferPhase, SftpDuplicatePolicy, SftpPathTransferOptions, SftpTransferProgress,
    SftpTransferSummary,
};

impl RemoteFileService {
    /// Upload sibling paths into a selected directory with ordinary conflict handling as fallback.
    pub fn upload_paths_to_directory(
        &self,
        sources: &[(PathBuf, String)],
        destination: &str,
        control: SftpTransferControl,
        options: SftpPathTransferOptions,
        progress: impl FnMut(SftpTransferProgress) + Send + 'static,
    ) -> anyhow::Result<SftpTransferSummary> {
        anyhow::ensure!(!sources.is_empty(), "no paths to upload");
        let progress = Arc::new(Mutex::new(progress));
        if let Some(summary) =
            self.try_upload_archive(sources, destination, &control, &options, progress.clone())?
        {
            return Ok(summary);
        }
        let mut summary = SftpTransferSummary {
            remote_path: destination.to_owned(),
            local_path: sources[0].0.clone(),
            bytes: 0,
            skipped: true,
            retained_backups: Vec::new(),
        };
        for (index, (source, name)) in sources.iter().enumerate() {
            let target = self.child_path(&crate::sftp::RemoteFilePath::new(destination), name)?;
            let reporter = progress.clone();
            let bytes_so_far = summary.bytes;
            let total = sources.len() as u64;
            let uploaded = self.upload_direct(
                source.clone(),
                target.display_path,
                control.clone(),
                options.clone(),
                move |mut event| {
                    event.bytes_transferred = event.bytes_transferred.saturating_add(bytes_so_far);
                    event.total_bytes = None;
                    event.item_count_completed = Some(index as u64);
                    event.item_count_total = Some(total);
                    reporter.lock().expect("archive upload progress mutex")(event);
                },
            )?;
            summary.bytes = summary.bytes.saturating_add(uploaded.bytes);
            summary.skipped &= uploaded.skipped;
            summary.retained_backups.extend(uploaded.retained_backups);
        }
        Ok(summary)
    }

    /// Upload a gzipped tar archive to an SSH server and publish its extracted roots.
    /// Return `None` before publication when ordinary transfers should handle the batch.
    pub(super) fn try_upload_archive<F>(
        &self,
        sources: &[(PathBuf, String)],
        destination: &str,
        control: &SftpTransferControl,
        options: &SftpPathTransferOptions,
        reporter: Arc<Mutex<F>>,
    ) -> anyhow::Result<Option<SftpTransferSummary>>
    where
        F: FnMut(SftpTransferProgress) + Send + 'static,
    {
        // A shell command cannot preserve a different SFTP filename encoding or sudo lease.
        if sources.is_empty()
            || self.sftp_service.sudo_lease().is_some()
            || self.config.sftp.compatibility_mode
            || !crate::sftp::SftpPathCodec::from_ssh_config(&self.config)?.is_utf8()
            || self.backend()? != RemoteFileBackendKind::Sftp
            || destination.contains('\0')
        {
            return Ok(None);
        }
        let mut names = HashSet::new();
        if !sources
            .iter()
            .all(|(_, name)| valid_name(name) && names.insert(name))
        {
            return Ok(None);
        }
        control.wait_if_paused_blocking()?;

        // Anchor relative paths before passing them to shell builtins and GNU/BusyBox tools.
        let directory = if destination.starts_with('/') {
            destination.to_owned()
        } else {
            format!("./{destination}")
        };
        let directory_arg = shell_quote(&directory);
        let distinct_roots = sources
            .iter()
            .map(|(_, name)| {
                let name = shell_quote(&format!("./{name}"));
                format!("test ! -e {name} && test ! -L {name}")
            })
            .collect::<Vec<_>>()
            .join(" && ");
        let probe = format!(
            "cd {directory_arg} && tar --no-same-owner --no-same-permissions --help >/dev/null 2>&1 && mv -nT --help >/dev/null 2>&1 && command -v find >/dev/null && {distinct_roots}"
        );
        if !self
            .archive_exec(&probe, Duration::from_secs(10))
            .is_ok_and(|status| status == Some(0))
        {
            tracing::debug!(
                roots = sources.len(),
                "archive upload probe unavailable or destination already exists"
            );
            return Ok(None);
        }

        let local_path = sources[0].0.clone();
        let result_path = if let [(_, name)] = sources {
            self.child_path(&crate::sftp::RemoteFilePath::new(destination), name)?
                .display_path
        } else {
            destination.to_owned()
        };
        let phase = |phase, bytes_transferred, total_bytes| SftpTransferProgress {
            phase: Some(phase),
            remote_path: result_path.clone(),
            local_path: local_path.clone(),
            bytes_transferred,
            total_bytes,
            item_count_completed: None,
            item_count_total: Some(sources.len() as u64),
        };
        reporter.lock().expect("archive progress mutex")(phase(
            FileTransferPhase::Scanning,
            0,
            None,
        ));
        let local_temp = tempfile::tempdir()?;
        let bundle = local_temp.path().join("upload.tar.gz");
        if !write_archive(&bundle, sources, control)? {
            return Ok(None);
        }
        let stage = format!(
            "{}/.nyaterm-upload-{}",
            directory.trim_end_matches('/'),
            uuid::Uuid::new_v4()
        );
        let stage_arg = shell_quote(&stage);
        let staged_archive = format!("{stage}/upload.tar.gz");
        let staged_archive_arg = shell_quote(&staged_archive);
        control.wait_if_paused_blocking()?;
        anyhow::ensure!(
            self.archive_exec(
                &format!("umask 077 && mkdir {stage_arg}"),
                Duration::from_secs(10)
            )? == Some(0),
            "could not create remote archive staging directory"
        );

        // Cleanup is independent of cancellation and runs on transfer and extraction failures.
        let result = (|| {
            let update = reporter.clone();
            let reported_target = result_path.clone();
            let reported_source = local_path.clone();
            let transfer = self.sftp()?.upload_path_with_progress_and_path_options(
                bundle,
                &staged_archive,
                control.clone(),
                SftpPathTransferOptions::new(
                    SftpDuplicatePolicy::Skip,
                    None,
                    options.transfer_options().clone(),
                ),
                move |mut event| {
                    event.remote_path.clone_from(&reported_target);
                    event.local_path.clone_from(&reported_source);
                    update.lock().expect("archive progress mutex")(event);
                },
            )?;
            anyhow::ensure!(!transfer.skipped, "remote archive upload was skipped");
            control.wait_if_paused_blocking()?;
            reporter.lock().expect("archive progress mutex")(phase(
                FileTransferPhase::Committing,
                transfer.bytes,
                Some(transfer.bytes),
            ));
            let content = shell_quote(&format!("{stage}/content"));
            let moves = sources
                .iter()
                .map(|(_, name)| {
                    let target = shell_quote(&format!("./{name}"));
                    let source = shell_quote(&format!(
                        "{}/content/{name}",
                        stage.rsplit('/').next().expect("staging name")
                    ));
                    format!("mv -nT -- {source} {target} && test ! -e {source}")
                })
                .collect::<Vec<_>>()
                .join(" && ");
            let time_flag = if options.transfer_options().preserve_timestamps {
                ""
            } else {
                "-m "
            };
            // Match SFTP's configured file mode independently of the remote umask.
            // Directories still use the remote umask.
            let set_mode = options
                .transfer_options()
                .default_file_mode
                .map_or_else(String::new, |mode| {
                    format!("find {content} -type f -exec chmod {mode:o} {{}} + && ")
                });
            let extract = format!(
                "mkdir {content} && tar {time_flag}--no-same-owner --no-same-permissions -xzf {staged_archive_arg} -C {content} && {set_mode}cd {directory_arg} && {distinct_roots} && {moves}"
            );
            let status = self.archive_exec(&extract, Duration::from_secs(600))?;
            anyhow::ensure!(
                status == Some(0),
                "remote archive extraction or publication failed (status {status:?})"
            );
            Ok(SftpTransferSummary {
                retained_backups: Vec::new(),
                remote_path: result_path.clone(),
                local_path: local_path.clone(),
                bytes: transfer.bytes,
                skipped: false,
            })
        })();
        let cleanup = self.archive_exec(&format!("rm -rf -- {stage_arg}"), Duration::from_secs(20));
        if !matches!(cleanup, Ok(Some(0))) {
            tracing::warn!(outcome = ?cleanup, "could not remove remote archive staging directory");
        }
        result.map(Some)
    }

    /// Run a bounded shell command and retain only its exit status.
    fn archive_exec(&self, command: &str, timeout: Duration) -> anyhow::Result<Option<u32>> {
        run_ssh_command(
            self.config.clone(),
            self.multiplex.clone(),
            command.as_bytes().to_vec(),
            timeout,
        )
        .map(|output| output.exit_status)
    }
}

/// Return false for paths whose representation would differ from ordinary uploads.
fn valid_name(name: &str) -> bool {
    !name.is_empty() && !matches!(name, "." | "..") && !name.contains(['/', '\\', '\0'])
}

/// Write only regular files and directories, checking pause/cancel during compression.
fn write_archive(
    bundle: &Path,
    sources: &[(PathBuf, String)],
    control: &SftpTransferControl,
) -> anyhow::Result<bool> {
    let encoder = GzEncoder::new(fs::File::create(bundle)?, Compression::fast());
    let mut archive = tar::Builder::new(encoder);
    let mut pending: Vec<_> = sources
        .iter()
        .map(|(path, name)| (path.clone(), PathBuf::from(name)))
        .collect();
    while let Some((path, name)) = pending.pop() {
        control.wait_if_paused_blocking()?;
        let metadata = path.symlink_metadata()?;
        if !metadata.is_dir() && !metadata.is_file() {
            return Ok(false);
        }
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&metadata);
        let mode = if metadata.is_dir() { 0o777 } else { 0o666 };
        header.set_mode(mode);
        if metadata.is_dir() {
            archive.append_data(&mut header, &name, io::empty())?;
            for entry in path.read_dir()? {
                let entry = entry?;
                let file_name = entry.file_name();
                if !file_name.to_str().is_some_and(valid_name) {
                    return Ok(false);
                }
                pending.push((entry.path(), name.join(file_name)));
            }
        } else {
            let file = fs::File::open(path)?;
            archive.append_data(&mut header, &name, TransferArchiveReader { file, control })?;
        }
    }
    archive.into_inner()?.finish()?;
    Ok(true)
}

struct TransferArchiveReader<'a> {
    file: fs::File,
    control: &'a SftpTransferControl,
}

impl Read for TransferArchiveReader<'_> {
    /// Keep a single large source file interruptible while tar reads it.
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.control
            .wait_if_paused_blocking()
            .map_err(io::Error::other)?;
        self.file.read(buffer)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use flate2::read::GzDecoder;

    use super::write_archive;
    use crate::sftp::SftpTransferControl;

    /// A gzip-compressed batch keeps sibling roots and names with spaces and Unicode.
    #[test]
    fn archive_preserves_batch_layout() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let directory = root.path().join("source");
        fs::create_dir(&directory)?;
        fs::write(directory.join("页面 a.txt"), "hello")?;
        let file = root.path().join("other.txt");
        fs::write(&file, "world")?;
        let bundle = root.path().join("upload.tar.gz");
        let sources = [(directory, "my dist".into()), (file, "other.txt".into())];
        assert!(write_archive(
            &bundle,
            &sources,
            &SftpTransferControl::new()
        )?);
        let unpacked = root.path().join("unpacked");
        tar::Archive::new(GzDecoder::new(fs::File::open(bundle)?)).unpack(&unpacked)?;
        assert_eq!(
            fs::read_to_string(unpacked.join("my dist/页面 a.txt"))?,
            "hello"
        );
        assert_eq!(fs::read_to_string(unpacked.join("other.txt"))?, "world");
        Ok(())
    }
}
