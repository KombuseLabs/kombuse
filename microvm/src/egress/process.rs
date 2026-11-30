//! A child's output kept while it runs, and its end waited for or forced.

use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Child;
use tokio::task::JoinHandle;

/// The start of a stream, and how much came after it.
#[derive(Debug, Default)]
pub(crate) struct Kept {
    /// The first bytes, up to the limit.
    pub(crate) bytes: Vec<u8>,
    /// How many bytes came after them and were dropped.
    pub(crate) more: u64,
}

impl Kept {
    /// The kept bytes as text, trimmed, with a note of what was dropped.
    pub(crate) fn text(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.bytes).trim().to_owned();
        if self.more > 0 {
            text.push_str(&format!(" ({} more bytes)", self.more));
        }
        text
    }
}

/// Reads `stream` to its end in a task of its own, keeping its first
/// `limit` bytes and counting the rest, so that the program writing it
/// never blocks on a full pipe.
pub(crate) fn keep_start<R>(stream: R, limit: usize) -> JoinHandle<Kept>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut stream = stream;
        let mut kept = Kept::default();
        let mut chunk = [0u8; 8192];
        loop {
            let n = match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let take = n.min(limit.saturating_sub(kept.bytes.len()));
            kept.bytes.extend_from_slice(&chunk[..take]);
            kept.more += (n - take) as u64;
        }
        kept
    })
}

/// Waits for `child` up to `limit`. A child still running then is killed
/// and reaped, and `None` says so.
pub(crate) async fn wait_or_kill(
    child: &mut Child,
    limit: Duration,
) -> io::Result<Option<ExitStatus>> {
    match tokio::time::timeout(limit, child.wait()).await {
        Ok(status) => status.map(Some),
        Err(_elapsed) => {
            let _ = child.kill().await;
            Ok(None)
        }
    }
}
