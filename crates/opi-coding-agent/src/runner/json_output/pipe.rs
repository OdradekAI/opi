use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{SendFlags, send};
use tokio_util::sync::CancellationToken;

use super::{CANCEL_POLL, Failure};

pub(super) struct OutputPipe {
    file: File,
    socket: bool,
}

impl OutputPipe {
    pub(super) fn from_stdout(stdout: &io::Stdout, _: &CancellationToken) -> Option<Self> {
        // Capture the descriptor before inspecting it. MSG_DONTWAIT is local
        // to send(), and reopening a FIFO gives us independent status flags.
        let file = File::from(stdout.as_fd().try_clone_to_owned().ok()?);
        let metadata = file.metadata().ok()?;
        let socket = metadata.file_type().is_socket();
        let file = if socket {
            file
        } else if metadata.file_type().is_fifo() {
            use std::os::fd::AsRawFd;
            let fd = file.as_raw_fd();
            let nonblocking = OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(format!("/proc/self/fd/{fd}"))
                .ok()?;
            let reopened = nonblocking.metadata().ok()?;
            if (metadata.dev(), metadata.ino()) != (reopened.dev(), reopened.ino()) {
                return None;
            }
            nonblocking
        } else {
            return None;
        };
        Some(Self { file, socket })
    }

    pub(super) fn finish(&mut self, _interrupted: bool) {}

    pub(super) fn line(
        &mut self,
        mut rest: &[u8],
        cancel: &CancellationToken,
    ) -> Result<(), Failure> {
        let start = std::time::Instant::now();
        while !rest.is_empty() {
            let result = if self.socket {
                send(&self.file, rest, SendFlags::DONTWAIT | SendFlags::NOSIGNAL)
                    .map_err(io::Error::from)
            } else {
                self.file.write(rest)
            };
            match result {
                Ok(0) => return Err(Failure::Io(io::ErrorKind::WriteZero)),
                Ok(n) => rest = &rest[n..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let timeout = Timespec::try_from(CANCEL_POLL).expect("short polling interval");
                    let mut fd = [PollFd::new(&self.file, PollFlags::OUT)];
                    match poll(&mut fd, Some(&timeout)) {
                        Ok(0) if cancel.is_cancelled() => return Err(Failure::Cancelled),
                        Ok(_) | Err(rustix::io::Errno::INTR) => {}
                        Err(e) => return Err(Failure::Io(io::Error::from(e).kind())),
                    }
                }
                Err(error) => return Err(Failure::Io(error.kind())),
            }
            if !rest.is_empty() && cancel.is_cancelled() && start.elapsed() >= CANCEL_POLL {
                return Err(Failure::Cancelled);
            }
        }
        Ok(())
    }
}
