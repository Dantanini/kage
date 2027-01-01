//! Classify a local upload by the bytes taken by HTTP and its Telegram receipt.
use std::{
    io,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use teloxide::{
    RequestError,
    types::{InputFile, Message},
};
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, ReadBuf, Take},
    sync::Notify,
    time::{Instant, sleep_until},
};

/// Result of sending a local file, including whether a retry is safe.
#[derive(Debug)]
#[must_use]
pub enum DocumentOutcome {
    /// Telegram returned the posted message.
    Delivered(Message),
    /// The stream was incomplete or Telegram explicitly refused the request.
    NotDelivered(RequestError),
    /// HTTP took the file but no conclusive receipt arrived.
    Unknown,
}

#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub stall: Duration,
    pub receipt: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            stall: Duration::from_secs(30),
            receipt: Duration::from_secs(600),
        }
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Uploading { last_byte: Instant },
    AwaitingReceipt { since: Instant },
    ReadFailed(io::ErrorKind),
}

pub(super) struct Progress {
    phase: Mutex<Phase>,
    phase_changed: Notify,
}

struct CountingReader {
    file: Take<File>,
    progress: Arc<Progress>,
}

impl AsyncRead for CountingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let Self { file, progress } = &mut *self;
        let mut phase = progress.phase.lock().unwrap();
        if let Phase::ReadFailed(kind) = *phase {
            return Poll::Ready(Err(kind.into()));
        }
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        let result = std::task::ready!(Pin::new(&mut *file).poll_read(cx, buf));
        if let Err(e) = result {
            *phase = Phase::ReadFailed(e.kind());
            progress.phase_changed.notify_one();
            return Poll::Ready(Err(e));
        }
        // Take counts bytes against the size of the open file. A shorter
        // file must abort the multipart stream before Telegram can accept it.
        if file.limit() == 0 {
            if matches!(*phase, Phase::Uploading { .. }) {
                *phase = Phase::AwaitingReceipt {
                    since: Instant::now(),
                };
                progress.phase_changed.notify_one();
            }
        } else if buf.filled().len() == before {
            *phase = Phase::ReadFailed(io::ErrorKind::UnexpectedEof);
            progress.phase_changed.notify_one();
            return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
        } else {
            *phase = Phase::Uploading {
                last_byte: Instant::now(),
            };
        }
        Poll::Ready(Ok(()))
    }
}

impl Progress {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            phase: Mutex::new(Phase::Uploading {
                last_byte: Instant::now(),
            }),
            phase_changed: Notify::new(),
        })
    }

    pub(super) async fn open(self: &Arc<Self>, path: &Path) -> io::Result<InputFile> {
        let file = File::open(path).await?;
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        let reader = CountingReader {
            file: file.take(metadata.len()),
            progress: self.clone(),
        };
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        Ok(InputFile::read(reader).file_name(name))
    }

    pub(super) async fn receipt(
        &self,
        request: impl Future<Output = Result<Message, RequestError>>,
        limits: Limits,
    ) -> DocumentOutcome {
        tokio::select! {
            biased;
            result = request => match result {
                Ok(message) => DocumentOutcome::Delivered(message),
                Err(e @ (RequestError::Api(_) | RequestError::RetryAfter(_) | RequestError::MigrateToChatId(_) | RequestError::Io(_))) =>
                    DocumentOutcome::NotDelivered(e),
                Err(e) => match *self.phase.lock().unwrap() {
                    Phase::AwaitingReceipt { .. } => DocumentOutcome::Unknown,
                    Phase::ReadFailed(kind) => DocumentOutcome::NotDelivered(io::Error::from(kind).into()),
                    Phase::Uploading { .. } => DocumentOutcome::NotDelivered(e),
                },
            },
            outcome = self.watchdog(limits) => outcome,
        }
    }

    async fn watchdog(&self, limits: Limits) -> DocumentOutcome {
        loop {
            let deadline = {
                let mut phase = self.phase.lock().unwrap();
                match *phase {
                    Phase::Uploading { last_byte } => {
                        let deadline = last_byte + limits.stall;
                        if Instant::now() >= deadline {
                            // Stop the reader under the same lock as its last
                            // byte so cancellation cannot race a complete body.
                            *phase = Phase::ReadFailed(io::ErrorKind::TimedOut);
                            return DocumentOutcome::NotDelivered(
                                io::Error::new(io::ErrorKind::TimedOut, "document upload stalled")
                                    .into(),
                            );
                        }
                        deadline
                    }
                    Phase::AwaitingReceipt { since } => {
                        let deadline = since + limits.receipt;
                        if Instant::now() >= deadline {
                            return DocumentOutcome::Unknown;
                        }
                        deadline
                    }
                    Phase::ReadFailed(kind) => {
                        return DocumentOutcome::NotDelivered(io::Error::from(kind).into());
                    }
                }
            };
            tokio::select! {
                _ = sleep_until(deadline) => {}
                _ = self.phase_changed.notified() => {}
            }
        }
    }
}
