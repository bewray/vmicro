//! Windows named-pipe byte stream dialer.

#[cfg(windows)]
mod windows_impl {
    use crate::dial::{ByteStream, ByteStreamDialer};
    use std::{fs::OpenOptions, io, path::PathBuf, time::Instant};

    /// Connects the RPC client to a supplied Windows pipe endpoint.
    pub struct NamedPipeDialer {
        path: PathBuf,
    }

    impl NamedPipeDialer {
        /// Prepare the endpoint path; reject an empty path without opening it.
        pub fn new(path: impl Into<PathBuf>) -> io::Result<Self> {
            let path = path.into();
            if path.as_os_str().is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "RPC named pipe path is empty",
                ));
            }
            Ok(Self { path })
        }
    }

    impl ByteStreamDialer for NamedPipeDialer {
        type Stream = std::fs::File;
        fn dial(&self, deadline: Instant) -> io::Result<Self::Stream> {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "named pipe connect timed out",
                ));
            }
            OpenOptions::new().read(true).write(true).open(&self.path)
        }
    }

    impl ByteStream for std::fs::File {
        fn set_deadline(&mut self, deadline: Instant) -> io::Result<()> {
            if Instant::now() >= deadline {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "named pipe deadline exceeded",
                ))
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(windows)]
pub use windows_impl::NamedPipeDialer;

#[cfg(all(test, windows))]
mod tests {
    use super::NamedPipeDialer;
    use crate::dial::{ByteStreamDialer, DialerKind};
    use std::{io, time::Instant};

    #[test]
    fn windows_named_pipe_rejects_a_missing_endpoint_path() {
        assert_eq!(
            NamedPipeDialer::new("").err().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(DialerKind::named_pipe("").is_err());
    }

    #[test]
    fn windows_named_pipe_checks_expired_budget_before_opening_endpoint() {
        let DialerKind::NamedPipe(dialer) =
            DialerKind::named_pipe(r"\\.\pipe\bewray-ci-expired-no-open").unwrap();
        let deadline = Instant::now();
        assert_eq!(
            dialer.dial(deadline).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
