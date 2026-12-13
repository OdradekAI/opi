use std::fs::File;
use std::io::{self, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Instant;

use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED;
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{GetCurrentThreadId, OpenThread, THREAD_TERMINATE};

use super::{CANCEL_POLL, Failure, Writer};

thread_local! {
    // A prompt can resume on a different executor thread between events.
    static WRITING_THREAD: Option<Arc<OwnedHandle>> = {
        // SAFETY: OpenThread returns a new owned handle to this live thread.
        let handle = unsafe { OpenThread(THREAD_TERMINATE, 0, GetCurrentThreadId()) };
        (!handle.is_null()).then(|| Arc::new(unsafe { OwnedHandle::from_raw_handle(handle) }))
    };
}

// File::write on an overlapped handle may wait on an asynchronous request
// that CancelSynchronousIo cannot interrupt. Only use the inline path for a
// synchronous pipe. Unsupported queries go through the acknowledged writer.
fn synchronous_pipe(file: &File) -> bool {
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_MODE_INFORMATION, FILE_SYNCHRONOUS_IO_ALERT, FILE_SYNCHRONOUS_IO_NONALERT,
        FileModeInformation, NtQueryInformationFile,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    let mut status = IO_STATUS_BLOCK::default();
    let mut mode = FILE_MODE_INFORMATION::default();
    // SAFETY: file is owned and idle. FileModeInformation is synchronous
    // even on an asynchronous file object; the I/O manager supplies this
    // information from the file object's flags.
    let result = unsafe {
        NtQueryInformationFile(
            file.as_raw_handle(),
            &mut status,
            (&raw mut mode).cast(),
            size_of::<FILE_MODE_INFORMATION>() as u32,
            FileModeInformation,
        )
    };
    result == 0 && mode.Mode & (FILE_SYNCHRONOUS_IO_ALERT | FILE_SYNCHRONOUS_IO_NONALERT) != 0
}

type ActiveWrite = Arc<Mutex<Option<(Arc<OwnedHandle>, Instant)>>>;

struct Writing<'a>(&'a ActiveWrite);
impl Drop for Writing<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = None;
    }
}

pub(super) struct OutputPipe {
    file: File,
    active: ActiveWrite,
    fallback: Option<Writer>,
    wake: CancellationToken,
    stop: Option<mpsc::Sender<()>>,
    watcher: Option<thread::JoinHandle<()>>,
}

impl OutputPipe {
    pub(super) fn from_stdout(stdout: &io::Stdout, cancel: &CancellationToken) -> Option<Self> {
        let file = File::from(stdout.as_handle().try_clone_to_owned().ok()?);
        let mut server = 0;
        // SAFETY: file owns the queried handle and server is writable for the call.
        if unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut server) } == 0
            || !WRITING_THREAD.with(|thread| thread.is_some())
        {
            return None;
        }
        if !synchronous_pipe(&file) {
            return None;
        }
        let active = Arc::new(Mutex::new(None::<(Arc<OwnedHandle>, Instant)>));
        let pending = Arc::clone(&active);
        let wake = cancel.child_token();
        let waiting = wake.clone();
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let (stop, stopped) = mpsc::channel();
        let watcher = thread::Builder::new()
            .name("opi-json-interrupt".into())
            .spawn(move || {
                runtime.block_on(waiting.cancelled());
                while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(CANCEL_POLL) {
                    if let Some((thread, start)) = pending.lock().unwrap().as_ref()
                        && start.elapsed() >= CANCEL_POLL
                    {
                        // SAFETY: the mutex pins the thread to this pipe write until
                        // cancellation is issued. It cannot begin unrelated I/O.
                        unsafe { CancelSynchronousIo(thread.as_raw_handle()) };
                    }
                }
            })
            .ok()?;
        Some(Self {
            file,
            active,
            fallback: None,
            wake,
            stop: Some(stop),
            watcher: Some(watcher),
        })
    }

    pub(super) fn finish(&mut self, interrupted: bool) {
        self.stop.take();
        self.wake.cancel();
        if let Some(writer) = &mut self.fallback {
            writer.finish(interrupted);
        }
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }

    pub(super) fn line(&mut self, bytes: &[u8], cancel: &CancellationToken) -> Result<(), Failure> {
        let thread = WRITING_THREAD.with(Clone::clone);
        if self.fallback.is_some() || thread.is_none() {
            if self.fallback.is_none() {
                let file = self.file.try_clone().map_err(|e| Failure::Io(e.kind()))?;
                self.fallback = Some(Writer::new(file).map_err(|e| Failure::Io(e.kind()))?);
            }
            return self.fallback.as_mut().expect("fallback writer").line(
                std::str::from_utf8(bytes).expect("encoded JSON").to_owned(),
                cancel,
            );
        }
        *self.active.lock().unwrap() = Some((thread.expect("thread was checked"), Instant::now()));
        let _writing = Writing(&self.active);
        let mut rest = bytes;
        loop {
            match self.file.write(rest) {
                Ok(n) if n == rest.len() => break Ok(()),
                Ok(0) => break Err(Failure::Io(io::ErrorKind::WriteZero)),
                Ok(n) => rest = &rest[n..],
                Err(err)
                    if err.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32)
                        && cancel.is_cancelled() =>
                {
                    break Err(Failure::Cancelled);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => break Err(Failure::Io(err.kind())),
            }
        }
    }
}

impl Drop for OutputPipe {
    fn drop(&mut self) {
        self.finish(true);
    }
}
