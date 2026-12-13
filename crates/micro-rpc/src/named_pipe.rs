//! Windows named-pipe byte stream dialer.

#[cfg(windows)]
mod windows_impl {
    use crate::dial::{ByteStream, ByteStreamDialer};
    use std::{fs::OpenOptions, io, path::PathBuf, time::Instant};

    pub struct NamedPipeDialer {
        path: PathBuf,
    }

    impl NamedPipeDialer {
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
