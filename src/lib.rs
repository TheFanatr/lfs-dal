mod protocol;

use anyhow::{Context as _, Result};
use futures_util::{io::AsyncReadExt, AsyncWriteExt};
use log::debug;
use opendal::Operator;
use protocol::*;
use std::path::PathBuf;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

const DEFAULT_BUF_SIZE: usize = 8 * 1024 * 1024;

pub struct Agent {
    remote_op: Operator,
    sender: tokio::sync::mpsc::Sender<String>,
    tasks: tokio::task::JoinSet<std::io::Result<()>>,
    root: PathBuf,
}

impl Agent {
    pub fn new(remote_op: Operator, sender: tokio::sync::mpsc::Sender<String>) -> Self {
        Self {
            remote_op,
            sender,
            tasks: tokio::task::JoinSet::new(),
            root: PathBuf::from(".git/lfs/tmp"),
        }
    }

    pub fn with_staging_dir(mut self, dir: PathBuf) -> Self {
        self.root = dir;
        self
    }

    pub async fn process(&mut self, request: &str) -> Result<()> {
        debug!("transfer request received");
        let request: Request = serde_json::from_str(request).context("invalid request")?;
        match request {
            Request::Init => self.init().await?,
            Request::Upload { oid, path, size } => self.upload(oid, path, size).await,
            Request::Download { oid, size } => self.download(oid, size).await,
            Request::Terminate => self.terminate().await?,
        };
        Ok(())
    }

    async fn init(&mut self) -> std::io::Result<()> {
        send_response(&self.sender, InitResponse::new().json()).await
    }

    async fn upload(&mut self, oid: String, path: String, expected_size: Option<u64>) {
        let remote_op = self.remote_op.clone();
        let sender = self.sender.clone();
        self.tasks.spawn(async move {
            let status: Result<Option<String>> = async {
                validate_oid(&oid)?;
                let expected_size = expected_size.context("missing object size")?;
                use futures_util::io::AsyncSeekExt;
                use sha2::{Digest, Sha256};

                let mut reader =
                    tokio::io::BufReader::new(tokio::fs::File::open(path).await?).compat();
                let (size, actual) = hash_reader(&mut reader).await?;
                anyhow::ensure!(size == expected_size, "local object size differs from LFS request");
                anyhow::ensure!(actual == oid, "local object checksum mismatch");
                match remote_op.stat(&oid).await {
                    Ok(meta) => {
                        anyhow::ensure!(
                            meta.content_length() == size,
                            "existing object size mismatch"
                        );
                        verify_remote(&remote_op, &oid, size).await?;
                        return Ok(None);
                    }
                    Err(e) if e.kind() == opendal::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }

                // OpenDAL 0.47.3 Drive uses a one-shot writer. Do not start a
                // new object upload that requires a second underlying chunk.
                let info = remote_op.info();
                anyhow::ensure!(
                    info.scheme() != opendal::Scheme::Gdrive
                        || info.full_capability().write_can_multi
                        || size <= DEFAULT_BUF_SIZE as u64,
                    "Google Drive backend does not support new uploads larger than 8 MiB"
                );
                reader.seek(std::io::SeekFrom::Start(0)).await?;
                let mut writer = remote_op.writer_with(&oid).chunk(DEFAULT_BUF_SIZE).await?;
                let transfer: Result<()> = async {
                    let mut digest = Sha256::new();
                    let mut bytes = 0u64;
                    let mut buf = vec![0u8; DEFAULT_BUF_SIZE];
                    loop {
                        let n = reader.read(&mut buf).await?;
                        if n == 0 {
                            break;
                        }
                        digest.update(&buf[..n]);
                        writer.write(buf[..n].to_vec()).await?;
                        bytes += n as u64;
                        send_response(
                            &sender,
                            ProgressResponse::new(oid.clone(), bytes, n as u64).json(),
                        )
                        .await?;
                    }
                    anyhow::ensure!(
                        bytes == size && format!("{:x}", digest.finalize()) == oid,
                        "local object changed during transfer"
                    );
                    Ok(())
                }
                .await;
                if let Err(e) = transfer {
                    let _ = writer.abort().await;
                    return Err(e);
                }
                writer.close().await?;
                // Report success only after the selected storage object reads back correctly.
                verify_remote(&remote_op, &oid, size).await?;
                Ok(None)
            }
            .await;
            send_response(&sender, TransferResponse::new(oid, status.map_err(public_transfer_error)).json()).await
        });
    }
    async fn download(&mut self, oid: String, expected_size: Option<u64>) {
        let remote_op = self.remote_op.clone();
        let sender = self.sender.clone();
        let temp_dir = self.root.clone();
        self.tasks.spawn(async move {
            let status: Result<Option<PathBuf>> = async {
                anyhow::ensure!(
                    oid.len() == 64
                        && oid
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                    "invalid object identity"
                );
                let expected_size = expected_size.context("missing object size")?;
                let meta = remote_op.stat(&oid).await?;
                anyhow::ensure!(meta.content_length() == expected_size, "remote object size differs from LFS request");
                tokio::fs::create_dir_all(&temp_dir).await?;
                let temp = tempfile::Builder::new()
                    .prefix("lfs-dal-")
                    .tempfile_in(&temp_dir)?;
                let mut reader = remote_op
                    .reader_with(&oid)
                    .chunk(DEFAULT_BUF_SIZE)
                    .await?
                    .into_futures_async_read(0..meta.content_length())
                    .await?;
                let mut writer =
                    tokio::io::BufWriter::new(tokio::fs::File::from_std(temp.reopen()?))
                        .compat_write();
                copy_with_progress(&sender, &oid, &mut reader, &mut writer).await?;
                writer.close().await?;
                drop(writer);

                // Validate staged bytes before returning a path to Git LFS.
                // Never populate its final object cache directly.
                use sha2::{Digest, Sha256};
                let mut staged = tokio::fs::File::from_std(temp.reopen()?).compat();
                let mut digest = Sha256::new();
                let mut bytes = 0u64;
                let mut buf = vec![0u8; DEFAULT_BUF_SIZE];
                loop {
                    let n = staged.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    bytes += n as u64;
                    digest.update(&buf[..n]);
                }
                drop(staged);
                anyhow::ensure!(bytes == meta.content_length(), "object size mismatch");
                anyhow::ensure!(
                    format!("{:x}", digest.finalize()) == oid,
                    "object checksum mismatch"
                );
                let (_, path) = temp.keep().map_err(|e| e.error)?;
                Ok(Some(path))
            }
            .await;
            let cleanup = status.as_ref().ok().and_then(|p| p.clone());
            let reply = status.map(|p| p.map(|path| path.to_string_lossy().into_owned()));
            let result = send_response(&sender, TransferResponse::new(oid, reply.map_err(public_transfer_error)).json()).await;
            // A closed channel cannot deliver a staging path to Git LFS.
            // Reclaim only the exact temporary path owned by this transfer.
            if result.is_err() {
                if let Some(path) = cleanup {
                    let _ = tokio::fs::remove_file(path).await;
                }
            }
            result
        });
    }
    async fn terminate(&mut self) -> Result<()> {
        let mut failed = false;
        while let Some(result) = self.tasks.join_next().await {
            if !matches!(result, Ok(Ok(()))) {
                failed = true;
            }
        }
        anyhow::ensure!(!failed, "one or more transfer workers failed before completion");
        Ok(())
    }
}

fn public_transfer_error(error: anyhow::Error) -> String {
    if let Some(e) = error.downcast_ref::<opendal::Error>() {
        return format!("storage operation failed ({:?})", e.kind());
    }
    let message=error.to_string();
    match message.as_str() {
        "invalid object identity" | "missing object size" | "local object size differs from LFS request"
        | "remote object size differs from LFS request" | "local object checksum mismatch"
        | "existing object size mismatch" | "local object changed during transfer"
        | "object size mismatch" | "object checksum mismatch"
        | "remote object size mismatch" | "remote object checksum mismatch"
        | "Google Drive backend does not support new uploads larger than 8 MiB" => message,
        _ => "transfer failed; check local file access and authorized storage configuration".into(),
    }
}

fn validate_oid(oid: &str) -> Result<()> {
    anyhow::ensure!(
        oid.len() == 64
            && oid
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid object identity"
    );
    Ok(())
}

async fn hash_reader<R: AsyncReadExt + Unpin>(mut reader: R) -> Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    let mut bytes = 0u64;
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; DEFAULT_BUF_SIZE];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        digest.update(&buf[..n]);
    }
    Ok((bytes, format!("{:x}", digest.finalize())))
}

async fn verify_remote(op: &Operator, oid: &str, size: u64) -> Result<()> {
    let meta = op.stat(oid).await?;
    anyhow::ensure!(meta.content_length() == size, "remote object size mismatch");
    let reader = op
        .reader_with(oid)
        .chunk(DEFAULT_BUF_SIZE)
        .await?
        .into_futures_async_read(0..size)
        .await?;
    let (actual_size, actual_oid) = hash_reader(reader).await?;
    anyhow::ensure!(
        actual_size == size && actual_oid == oid,
        "remote object checksum mismatch"
    );
    Ok(())
}
async fn send_response(sender: &tokio::sync::mpsc::Sender<String>, msg: String) -> std::io::Result<()> {
    sender.send(msg).await.map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "transfer reply channel closed"))?;
    debug!("transfer response sent");
    Ok(())
}

async fn copy_with_progress<R, W>(
    progress_sender: &tokio::sync::mpsc::Sender<String>,
    oid: &str,
    mut reader: R,
    mut writer: W,
) -> tokio::io::Result<u64>
where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let mut bytes_so_far: u64 = 0;
    let mut buf = vec![0; DEFAULT_BUF_SIZE];

    loop {
        let bytes_since_last = reader.read(&mut buf).await?;
        if bytes_since_last == 0 {
            break;
        }
        writer.write_all(&buf[..bytes_since_last]).await?;
        bytes_so_far += bytes_since_last as u64;
        send_response(
            progress_sender,
            ProgressResponse::new(oid.into(), bytes_so_far, bytes_since_last as u64).json(),
        )
        .await?;
    }

    Ok(bytes_so_far)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use tempfile::NamedTempFile;
    use tokio::sync::mpsc::error::TryRecvError;

    fn agent_with_buf() -> (Agent, tokio::sync::mpsc::Receiver<String>) {
        let remote_op = opendal::Operator::new(opendal::services::Memory::default())
            .unwrap()
            .finish();
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        let agent = Agent::new(remote_op, tx);
        (agent, rx)
    }

    #[test]
    fn arbitrary_error_details_are_not_exposed() {
        let sentinel = "generated-sensitive-error-detail";
        let message = public_transfer_error(anyhow::anyhow!("{}", sentinel));
        assert!(!message.contains(sentinel));
        assert_eq!(
            public_transfer_error(anyhow::anyhow!("remote object checksum mismatch")),
            "remote object checksum mismatch"
        );
    }

    #[tokio::test]
    async fn init() {
        let (mut agent, mut output) = agent_with_buf();
        agent.process(r#"{"event":"init"}"#).await.unwrap();
        assert_eq!(&output.recv().await.unwrap(), "{}");
        assert_eq!(output.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn upload() {
        use sha2::{Digest, Sha256};
        let (mut agent, mut output) = agent_with_buf();
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"test").unwrap();
        let oid = format!("{:x}", Sha256::digest(b"test"));
        let request =
            serde_json::json!({"event":"upload","oid":oid,"size":4,"path":file.path()}).to_string();
        agent.process(&request).await.unwrap();
        let progress: serde_json::Value =
            serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        assert_eq!(progress["event"], "progress");
        let complete: serde_json::Value =
            serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        assert!(complete.get("error").is_none());
        assert_eq!(
            agent.remote_op.read(&oid).await.unwrap().to_bytes(),
            b"test".as_slice()
        );
        // A second upload verifies the existing immutable object without rewriting.
        agent.process(&request).await.unwrap();
        let duplicate: serde_json::Value =
            serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        assert!(duplicate.get("error").is_none());
        assert_eq!(
            agent.remote_op.read(&oid).await.unwrap().to_bytes(),
            b"test".as_slice()
        );
    }

    #[tokio::test]
    async fn upload_wrong_source_rejected_without_remote_object() {
        use sha2::{Digest, Sha256};
        let (mut agent, mut output) = agent_with_buf();
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"bad!").unwrap();
        let oid = format!("{:x}", Sha256::digest(b"test"));
        agent
            .process(
                &serde_json::json!({"event":"upload","oid":oid,"size":4,"path":file.path()}).to_string(),
            )
            .await
            .unwrap();
        let result: serde_json::Value =
            serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        assert!(result.get("error").is_some());
        assert_eq!(
            agent.remote_op.stat(&oid).await.unwrap_err().kind(),
            opendal::ErrorKind::NotFound
        );
    }

    #[tokio::test]
    async fn upload_existing_wrong_bytes_not_overwritten() {
        use sha2::{Digest, Sha256};
        let (mut agent, mut output) = agent_with_buf();
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"test").unwrap();
        let oid = format!("{:x}", Sha256::digest(b"test"));
        agent.remote_op.write(&oid, "bad!").await.unwrap();
        agent
            .process(
                &serde_json::json!({"event":"upload","oid":oid,"size":4,"path":file.path()}).to_string(),
            )
            .await
            .unwrap();
        let result: serde_json::Value =
            serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        assert!(result.get("error").is_some());
        assert_eq!(
            agent.remote_op.read(&oid).await.unwrap().to_bytes(),
            b"bad!".as_slice()
        );
    }
    #[tokio::test]
    async fn download() {
        use sha2::{Digest, Sha256};
        let oid = format!("{:x}", Sha256::digest(b"test"));
        let tempdir = tempfile::tempdir().unwrap();
        let (mut agent, mut output) = agent_with_buf();
        agent.root = tempdir.path().join(".git/lfs/tmp");
        agent.remote_op.write(&oid, "test").await.unwrap();
        agent
            .process(&serde_json::json!({"event":"download","oid":oid,"size":4}).to_string())
            .await
            .unwrap();
        let progress: serde_json::Value =
            serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        assert_eq!(progress["event"], "progress");
        let complete: serde_json::Value =
            serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        assert_eq!(complete["event"], "complete");
        assert!(complete.get("error").is_none());
        let path = PathBuf::from(complete["path"].as_str().unwrap());
        assert!(path.starts_with(tempdir.path().join(".git/lfs/tmp")));
        assert_eq!(std::fs::read(path).unwrap(), b"test");
        assert!(!tempdir.path().join(".git/lfs/objects").exists());
    }

    #[tokio::test]
    async fn corrupt_download_never_exposes_final_path() {
        use sha2::{Digest, Sha256};
        let oid = format!("{:x}", Sha256::digest(b"test"));
        let tempdir = tempfile::tempdir().unwrap();
        let (mut agent, mut output) = agent_with_buf();
        agent.root = tempdir.path().join(".git/lfs/tmp");
        agent.remote_op.write(&oid, "badd").await.unwrap();
        agent
            .process(&serde_json::json!({"event":"download","oid":oid,"size":4}).to_string())
            .await
            .unwrap();
        let _: serde_json::Value = serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        let complete: serde_json::Value =
            serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        assert!(complete.get("error").is_some());
        assert!(complete.get("path").is_none());
        assert!(!tempdir.path().join(".git/lfs/objects").exists());
        assert_eq!(
            std::fs::read_dir(tempdir.path().join(".git/lfs/tmp"))
                .unwrap()
                .count(),
            0
        );
    }
    #[tokio::test]
    async fn upload_size_disagreement_does_not_publish_object() {
        use sha2::{Digest, Sha256};
        let (mut agent, mut output) = agent_with_buf();
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"test").unwrap();
        let oid = format!("{:x}", Sha256::digest(b"test"));
        let request = serde_json::json!({"event":"upload","oid":oid,"size":5,"path":file.path()});
        agent.process(&request.to_string()).await.unwrap();
        let result: serde_json::Value = serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        assert_eq!(result["event"], "complete");
        assert_eq!(result["error"]["message"], "local object size differs from LFS request");
        assert_eq!(agent.remote_op.stat(&oid).await.unwrap_err().kind(), opendal::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn download_size_disagreement_never_stages_file() {
        use sha2::{Digest, Sha256};
        let oid = format!("{:x}", Sha256::digest(b"test"));
        let tempdir = tempfile::tempdir().unwrap();
        let (mut agent, mut output) = agent_with_buf();
        agent.root = tempdir.path().join("staging");
        agent.remote_op.write(&oid, "test").await.unwrap();
        let request = serde_json::json!({"event":"download","oid":oid,"size":5});
        agent.process(&request.to_string()).await.unwrap();
        let result: serde_json::Value = serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        assert_eq!(result["event"], "complete");
        assert_eq!(result["error"]["message"], "remote object size differs from LFS request");
        assert!(result.get("path").is_none());
        assert!(!agent.root.exists());
    }

    #[tokio::test]
    async fn missing_size_is_an_item_error_not_a_process_error() {
        use sha2::{Digest, Sha256};
        let oid = format!("{:x}", Sha256::digest(b"test"));
        let (mut agent, mut output) = agent_with_buf();
        let request = serde_json::json!({"event":"download","oid":oid});
        agent.process(&request.to_string()).await.unwrap();
        let result: serde_json::Value = serde_json::from_str(&output.recv().await.unwrap()).unwrap();
        assert_eq!(result["error"]["message"], "missing object size");
        agent.process(r#"{"event":"init"}"#).await.unwrap();
        assert_eq!(output.recv().await.unwrap(), "{}");
    }

    #[tokio::test]
    async fn terminate_reports_failed_worker_after_joining_remaining_workers() {
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
        let (mut agent, _output) = agent_with_buf();
        let finished = Arc::new(AtomicBool::new(false));
        let witness = Arc::clone(&finished);
        agent.tasks.spawn(async { panic!("generated worker failure"); });
        agent.tasks.spawn(async move { witness.store(true, Ordering::SeqCst); Ok(()) });
        let result = agent.process(r#"{"event":"terminate"}"#).await;
        assert_eq!(result.unwrap_err().to_string(), "one or more transfer workers failed before completion");
        assert!(finished.load(Ordering::SeqCst));
        assert!(agent.tasks.is_empty());
    }

    #[tokio::test]
    async fn disconnected_output_drops_staging_and_reports_worker_failure() {
        use sha2::{Digest, Sha256};
        let oid = format!("{:x}", Sha256::digest(b"test"));
        let tempdir = tempfile::tempdir().unwrap();
        let (mut agent, output) = agent_with_buf();
        agent.root = tempdir.path().join("staging");
        agent.remote_op.write(&oid, "test").await.unwrap();
        drop(output);
        assert!(agent.process(r#"{"event":"init"}"#).await.is_err());
        agent.process(&serde_json::json!({"event":"download","oid":oid,"size":4}).to_string()).await.unwrap();
        assert!(agent.process(r#"{"event":"terminate"}"#).await.is_err());
        assert_eq!(std::fs::read_dir(&agent.root).unwrap().count(), 0);
        assert_eq!(agent.remote_op.read(&oid).await.unwrap().to_bytes(), b"test".as_slice());
    }

    #[tokio::test]
    async fn disconnected_output_never_keeps_empty_download_path() {
        use sha2::{Digest, Sha256};
        let oid = format!("{:x}", Sha256::digest(b""));
        let tempdir = tempfile::tempdir().unwrap();
        let (mut agent, output) = agent_with_buf();
        agent.root = tempdir.path().join("staging");
        agent.remote_op.write(&oid, Vec::<u8>::new()).await.unwrap();
        drop(output);
        agent.process(&serde_json::json!({"event":"download","oid":oid,"size":0}).to_string()).await.unwrap();
        assert!(agent.process(r#"{"event":"terminate"}"#).await.is_err());
        assert_eq!(std::fs::read_dir(&agent.root).unwrap().count(), 0);
        assert_eq!(agent.remote_op.stat(&oid).await.unwrap().content_length(), 0);
    }

    #[tokio::test]
    async fn disconnected_output_aborts_unfinished_upload() {
        use sha2::{Digest, Sha256};
        let (mut agent, output) = agent_with_buf();
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"test").unwrap();
        let oid=format!("{:x}", Sha256::digest(b"test"));
        drop(output);
        agent.process(&serde_json::json!({"event":"upload","oid":oid,"size":4,"path":file.path()}).to_string()).await.unwrap();
        assert!(agent.process(r#"{"event":"terminate"}"#).await.is_err());
        assert_eq!(agent.remote_op.stat(&oid).await.unwrap_err().kind(), opendal::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn terminate() {
        let (mut agent, _) = agent_with_buf();
        agent.process(r#"{"event":"terminate"}"#).await.unwrap();
    }
}
