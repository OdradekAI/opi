//! Run-scoped NDJSON output with acknowledged writes and cancellable backpressure.

use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::{ExitCode, NonInteractiveResult};

#[cfg(target_os = "linux")]
#[path = "json_output/pipe.rs"]
mod pipe;
#[cfg(windows)]
#[path = "json_output/windows_pipe.rs"]
mod pipe;

const CANCEL_POLL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy)]
enum Failure {
    Io(io::ErrorKind),
    Cancelled,
}

struct Writer {
    sender: Option<SyncSender<String>>,
    written: Receiver<Result<(), io::ErrorKind>>,
    worker: Option<JoinHandle<()>>,
}

impl Writer {
    fn new(mut output: impl Write + Send + 'static) -> io::Result<Self> {
        // With one outstanding line, both queues can be reused for the run.
        // Capacity one also lets the worker acknowledge after cancellation.
        let (sender, receiver) = mpsc::sync_channel::<String>(1);
        let (acknowledge, written) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("opi-json-output".into())
            .spawn(move || {
                while let Ok(line) = receiver.recv() {
                    let result = output
                        .write_all(line.as_bytes())
                        .and_then(|()| output.flush())
                        .map_err(|error| error.kind());
                    let _ = acknowledge.send(result);
                    if result.is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            written,
            worker: Some(worker),
        })
    }

    fn line(&mut self, bytes: String, cancel: &CancellationToken) -> Result<(), Failure> {
        // No later line is submitted after cancellation or a write failure.
        // A successful acknowledgement means the submit slot is empty.
        self.sender
            .as_ref()
            .expect("active output")
            .send(bytes)
            .map_err(|_| Failure::Io(io::ErrorKind::BrokenPipe))?;
        loop {
            // Prefer a reported write failure to the cancellation it causes.
            match self.written.recv_timeout(CANCEL_POLL) {
                Ok(result) => return result.map_err(Failure::Io),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(Failure::Io(io::ErrorKind::BrokenPipe));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if cancel.is_cancelled() {
                return Err(Failure::Cancelled);
            }
        }
    }

    fn finish(&mut self, interrupted: bool) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            // On interruption an OS write may still be blocked. The CLI exits
            // after Agent cleanup; do not turn that interruption into a join hang.
            if !interrupted {
                let _ = worker.join();
            }
        }
    }
}

enum Target {
    Capture(String),
    Stream(Writer),
    #[cfg(any(target_os = "linux", windows))]
    Pipe(pipe::OutputPipe),
}

/// Destination for streaming JSON. Passing any [`Write`] value keeps that
/// writer's locking and flush behavior. A process which owns the stdout
/// protocol exclusively can select [`Self::stdout`].
pub struct JsonOutputWriter(Option<Box<dyn Write + Send>>);

impl JsonOutputWriter {
    /// Take over an already flushed stdout for the duration of the run.
    /// The caller must reserve stdout for these JSON lines until completion.
    pub fn stdout() -> Self {
        Self(None)
    }
}

impl<W: Write + Send + 'static> From<W> for JsonOutputWriter {
    fn from(writer: W) -> Self {
        Self(Some(Box::new(writer)))
    }
}

pub(super) struct JsonOutput {
    target: Target,
    failure: Option<Failure>,
    cancel: CancellationToken,
    finished: bool,
}

impl JsonOutput {
    pub(super) fn capture(cancel: CancellationToken) -> Self {
        Self {
            target: Target::Capture(String::new()),
            failure: None,
            cancel,
            finished: false,
        }
    }

    pub(super) fn stream(destination: JsonOutputWriter, cancel: CancellationToken) -> Self {
        #[cfg(any(target_os = "linux", windows))]
        if destination.0.is_none()
            && let Some(pipe) = pipe::OutputPipe::from_stdout(&io::stdout(), &cancel)
        {
            return Self {
                target: Target::Pipe(pipe),
                cancel,
                failure: None,
                finished: false,
            };
        }
        let writer = destination.0.unwrap_or_else(|| Box::new(io::stdout()));
        match Writer::new(writer) {
            Ok(writer) => Self {
                target: Target::Stream(writer),
                failure: None,
                cancel,
                finished: false,
            },
            Err(error) => {
                cancel.cancel();
                Self {
                    target: Target::Capture(String::new()),
                    failure: Some(Failure::Io(error.kind())),
                    cancel,
                    finished: false,
                }
            }
        }
    }

    pub(super) fn line(&mut self, mut json: String) {
        if self.finished || self.failure.is_some() {
            return;
        }
        json.push('\n');
        let result = match &mut self.target {
            Target::Capture(buffer) => {
                buffer.push_str(&json);
                Ok(())
            }
            Target::Stream(writer) => writer.line(json, &self.cancel),
            #[cfg(any(target_os = "linux", windows))]
            Target::Pipe(pipe) => pipe.line(json.as_bytes(), &self.cancel),
        };
        if let Err(error) = result {
            self.failure = Some(error);
            self.cancel.cancel();
        }
    }

    pub(super) fn complete(&mut self, mut result: NonInteractiveResult) -> NonInteractiveResult {
        // A callback that upgraded its Weak reference just before completion
        // can still arrive after the writer has closed.
        self.finished = true;
        match &mut self.target {
            Target::Capture(buffer) => result.stdout = std::mem::take(buffer),
            #[cfg(any(target_os = "linux", windows))]
            Target::Pipe(pipe) => pipe.finish(matches!(self.failure, Some(Failure::Cancelled))),
            Target::Stream(writer) => {
                writer.finish(matches!(self.failure, Some(Failure::Cancelled)))
            }
        }
        if let Some(failure) = self.failure {
            let (code, message) = match failure {
                Failure::Io(kind) => (
                    ExitCode::RuntimeFailure,
                    format!("opi: JSON output failed ({kind:?})"),
                ),
                Failure::Cancelled => {
                    (ExitCode::Interrupted, "opi: JSON output interrupted".into())
                }
            };
            if !result.stderr.is_empty() {
                result.stderr.push('\n');
            }
            result.stderr.push_str(&message);
            result.exit_code = code as i32;
        }
        result
    }
}
