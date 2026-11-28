//! Concrete listeners over the endpoint spellings a producer already understands.
//!
//! [`PresenterListener`] is a product seam: a product that owns its own transport implements it and
//! hands the presenter accepted connections. But most products want the same two sockets, and three
//! copies of that already existed in this tree before this module — in `vvmux`, in the gateway's
//! smoke test, and in this crate's own test presenter. A binding for another language needs one too,
//! and cannot supply a Rust trait implementation at all.
//!
//! So the ordinary cases live here, addressed the way [`vivid_protocol::wire::Endpoint`] addresses
//! them: `unix:/absolute/path` or `tcp:host:port`.

// Rust guideline compliant 2026-10-07

#[cfg(any(unix, windows))]
use mio::net::TcpListener;
#[cfg(unix)]
use mio::net::UnixListener;
use std::io;
#[cfg(not(any(unix, windows)))]
use std::net::TcpListener;
use std::net::{Shutdown, TcpStream};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;

use vivid_protocol::wire::Endpoint;

use super::listener::{ConnectionCancel, PresenterListener, Transport};

/// A presenter listener on a Unix socket or a TCP port.
///
/// `tcp:127.0.0.1:0` binds an ephemeral port; [`endpoint`](Self::endpoint) then reports the port the
/// operating system chose, which is what a caller hands to a producer.
#[derive(Debug)]
pub struct SocketListener {
    kind: Bound,
    #[cfg(any(unix, windows))]
    poll: std::sync::Mutex<(mio::Poll, mio::Events)>,
    #[cfg(any(unix, windows))]
    wake: Arc<mio::Waker>,
    endpoint: String,
}

#[derive(Debug)]
enum Bound {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix {
        listener: UnixListener,
        path: PathBuf,
        identity: (u64, u64),
    },
}

impl SocketListener {
    /// Bind `unix:/absolute/path` or `tcp:host:port`.
    ///
    /// A Unix path is created with owner-only permissions, and removed when the listener drops. An
    /// existing path is an error rather than something to unlink: a live presenter may be serving
    /// it, and stealing its endpoint is worse than refusing.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid endpoint, an unavailable address, or a failure to
    /// initialize socket permissions or native readiness notifications.
    pub fn bind(endpoint: &str) -> io::Result<Self> {
        if let Some(address) = endpoint.strip_prefix("tcp:") {
            // Deliberately not `Endpoint::parse`: it refuses port 0, which is correct for a
            // producer dialling out and wrong for a listener asking the system for an ephemeral
            // port. The loopback restriction it enforces is kept, because a presenter binding a
            // routable interface would expose an authenticated endpoint to the network.
            let parsed = address
                .parse::<std::net::SocketAddrV4>()
                .map_err(|_| invalid("TCP endpoint is not an IPv4 socket address"))?;
            if *parsed.ip() != std::net::Ipv4Addr::LOCALHOST {
                return Err(invalid("TCP endpoint must use exact 127.0.0.1"));
            }
            let listener = TcpListener::bind(std::net::SocketAddr::V4(parsed))?;
            let resolved = format!("tcp:{}", listener.local_addr()?);
            return Self::from_bound(Bound::Tcp(listener), resolved);
        }

        let endpoint = Endpoint::parse(endpoint)?;
        let path = endpoint
            .as_unix()
            .ok_or_else(|| invalid("expected a Unix presenter endpoint"))?;
        #[cfg(unix)]
        {
            let listener = UnixListener::bind(path)?;
            let resolved = format!("unix:{}", path.display());
            let metadata = std::fs::symlink_metadata(path)?;
            let bound = Bound::Unix {
                identity: (metadata.dev(), metadata.ino()),
                listener,
                path: path.to_path_buf(),
            };
            owner_only(path)?;
            Self::from_bound(bound, resolved)
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unix endpoints are not available on this platform",
            ))
        }
    }

    fn from_bound(kind: Bound, endpoint: String) -> io::Result<Self> {
        #[cfg(any(unix, windows))]
        let poll = mio::Poll::new()?;
        #[cfg(any(unix, windows))]
        let wake = Arc::new(mio::Waker::new(poll.registry(), mio::Token(1))?);
        let mut listener = Self {
            kind,
            endpoint,
            #[cfg(any(unix, windows))]
            poll: std::sync::Mutex::new((poll, mio::Events::with_capacity(2))),
            #[cfg(any(unix, windows))]
            wake,
        };
        #[cfg(any(unix, windows))]
        {
            #[cfg(windows)]
            let Bound::Tcp(source) = &mut listener.kind;
            #[cfg(unix)]
            let source: &mut dyn mio::event::Source = match &mut listener.kind {
                Bound::Tcp(tcp) => tcp,
                Bound::Unix { listener, .. } => listener,
            };
            listener
                .poll
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .0
                .registry()
                .register(source, mio::Token(0), mio::Interest::READABLE)?;
        }
        Ok(listener)
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(unix)]
fn owner_only(path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

impl Drop for Bound {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Self::Unix { path, identity, .. } = self
            && std::fs::symlink_metadata(&*path)
                .is_ok_and(|current| (current.dev(), current.ino()) == *identity)
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl PresenterListener for SocketListener {
    fn endpoint(&self) -> String {
        self.endpoint.clone()
    }

    #[cfg(any(unix, windows))]
    fn shutdown_handle(&self) -> Option<ConnectionCancel> {
        let wake = Arc::clone(&self.wake);
        Some(ConnectionCancel::new(move || {
            let _ = wake.wake();
        }))
    }

    fn accept(&self) -> io::Result<Transport> {
        #[cfg(any(unix, windows))]
        loop {
            match self.accept_ready() {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            let mut guard = self.poll.lock().unwrap_or_else(|e| e.into_inner());
            let (poll, events) = &mut *guard;
            poll.poll(events, None)?;
            if events.iter().any(|event| event.token() == mio::Token(1)) {
                return Err(io::ErrorKind::Interrupted.into());
            }
        }
        #[cfg(not(any(unix, windows)))]
        self.accept_ready()
    }
}

impl SocketListener {
    fn accept_ready(&self) -> io::Result<Transport> {
        match &self.kind {
            Bound::Tcp(listener) => {
                let (stream, peer) = listener.accept()?;
                if !matches!(peer, std::net::SocketAddr::V4(peer) if *peer.ip() == std::net::Ipv4Addr::LOCALHOST)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "presenter requires an exact IPv4 loopback peer",
                    ));
                }
                #[cfg(any(unix, windows))]
                let stream = TcpStream::from(stream);
                stream.set_nonblocking(false)?;
                Transport::from_tcp(stream)
            }
            #[cfg(unix)]
            Bound::Unix { listener, .. } => {
                let (stream, _) = listener.accept()?;
                let stream = std::os::unix::net::UnixStream::from(stream);
                stream.set_nonblocking(false)?;
                vivid_local_control::require_peer_owner(&stream)?;
                Transport::from_unix(stream)
            }
        }
    }
}

#[cfg(unix)]
struct UnixReader {
    stream: std::os::unix::net::UnixStream,
    timeout: Arc<std::sync::Mutex<Option<std::time::Duration>>>,
}

#[cfg(unix)]
impl io::Read for UnixReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let timeout = *self.timeout.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(wait) = timeout
            && !vivid_local_control::wait_unix_readable(&self.stream, wait)?
        {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.read(buffer)
    }
}

#[cfg(unix)]
impl Transport {
    /// Wraps a connected blocking Unix socket with cancellable reads and handshake deadlines.
    /// The caller checks peer credentials before handing over the socket.
    ///
    /// # Errors
    /// Returns an I/O error if the socket handles cannot be duplicated.
    pub fn from_unix(stream: std::os::unix::net::UnixStream) -> io::Result<Self> {
        let reader = stream.try_clone()?;
        let cancel = stream.try_clone()?;
        let timeout = Arc::new(std::sync::Mutex::new(None));
        Ok(Self::new(
            Box::new(UnixReader {
                stream: reader,
                timeout: Arc::clone(&timeout),
            }),
            Box::new(stream),
            ConnectionCancel::new(move || {
                let _ = cancel.shutdown(Shutdown::Both);
            }),
            Arc::new(move |duration| {
                *timeout.lock().unwrap_or_else(|e| e.into_inner()) = duration;
                Ok(())
            }),
        ))
    }
}

struct TcpReader {
    stream: Arc<TcpStream>,
    #[cfg(windows)]
    timeout: Arc<std::sync::Mutex<Option<std::time::Duration>>>,
}

impl io::Read for TcpReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        #[cfg(windows)]
        if let Some(timeout) = *self.timeout.lock().unwrap_or_else(|p| p.into_inner())
            && !vivid_local_control::wait_tcp_readable(&self.stream, timeout)?
        {
            return Err(io::ErrorKind::TimedOut.into());
        }
        (&*self.stream).read(buffer)
    }
}

pub(super) fn tcp_transport(stream: TcpStream) -> io::Result<Transport> {
    stream.set_nodelay(true)?;
    let writer = stream.try_clone()?;
    let reader = Arc::new(stream);
    let cancel = reader.clone();
    #[cfg(not(windows))]
    let timeout = {
        let deadline = reader.clone();
        Arc::new(move |timeout| deadline.set_read_timeout(timeout))
    };
    #[cfg(windows)]
    let wait = Arc::new(std::sync::Mutex::new(None));
    #[cfg(windows)]
    let timeout = {
        let wait = wait.clone();
        Arc::new(move |timeout| {
            *wait.lock().unwrap_or_else(|p| p.into_inner()) = timeout;
            Ok(())
        })
    };
    // SO_RCVTIMEO can leave a Winsock connection unusable after expiration.
    // Poll readiness instead, preserving both directions through idle periods.
    Ok(Transport::new(
        Box::new(TcpReader {
            stream: reader,
            #[cfg(windows)]
            timeout: wait,
        }),
        Box::new(writer),
        ConnectionCancel::new(move || {
            let _ = cancel.shutdown(Shutdown::Both);
        }),
        timeout,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tcp_listener_reports_the_port_the_system_chose() {
        let listener = SocketListener::bind("tcp:127.0.0.1:0").expect("bind");
        let endpoint = listener.endpoint();

        assert!(
            endpoint.starts_with("tcp:127.0.0.1:"),
            "endpoint: {endpoint}"
        );
        assert!(
            !endpoint.ends_with(":0"),
            "an ephemeral bind reports the resolved port, not the request: {endpoint}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn retiring_a_replaced_listener_preserves_the_new_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("current");
        let endpoint = format!("unix:{}", path.display());
        let first = SocketListener::bind(&endpoint).unwrap();
        std::fs::rename(&path, dir.path().join("old")).unwrap();
        let second = SocketListener::bind(&endpoint).unwrap();
        drop(first);
        std::os::unix::net::UnixStream::connect(&path).unwrap();
        drop(second);
        assert!(!path.exists());
    }

    #[test]
    fn idle_tcp_shutdown_retires_accept_without_a_final_connection() {
        use crate::presenter::{MediaConfig, VirtualVivid};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        struct Observed(SocketListener, mpsc::Sender<()>);

        impl PresenterListener for Observed {
            fn endpoint(&self) -> String {
                self.0.endpoint()
            }

            fn accept(&self) -> io::Result<Transport> {
                self.1.send(()).unwrap();
                self.0.accept()
            }

            fn shutdown_handle(&self) -> Option<ConnectionCancel> {
                self.0.shutdown_handle()
            }
        }

        let socket = SocketListener::bind("tcp:127.0.0.1:0").unwrap();
        let endpoint = socket.endpoint();
        let (tx, rx) = mpsc::channel();
        let presenter = VirtualVivid::start(Observed(socket, tx), MediaConfig::default()).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(150)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        let start = Instant::now();
        presenter.shutdown();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        SocketListener::bind(&endpoint).unwrap();
        println!("idle TCP listener retired in {:?}", start.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn idle_shutdown_releases_only_its_own_listener() {
        use crate::presenter::{MediaConfig, VirtualVivid};
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let peer = dir.path().join("peer");
        let start = |path: &std::path::Path| {
            let listener = SocketListener::bind(&format!("unix:{}", path.display())).unwrap();
            VirtualVivid::start(listener, MediaConfig::default()).unwrap()
        };
        let presenter = start(&first);
        let other = start(&peer);
        std::thread::sleep(Duration::from_millis(50));
        presenter.shutdown();
        let deadline = Instant::now() + Duration::from_secs(1);
        while first.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!first.exists(), "idle listener survived shutdown");
        std::os::unix::net::UnixStream::connect(peer).unwrap();
        other.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn a_unix_listener_is_owner_only_and_cleans_up_after_itself() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("presenter.sock");
        let endpoint = format!("unix:{}", path.display());

        {
            let listener = SocketListener::bind(&endpoint).expect("bind");
            assert_eq!(listener.endpoint(), endpoint);

            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "the socket is owner-only");

            assert!(
                SocketListener::bind(&endpoint).is_err(),
                "a live endpoint is refused rather than stolen from whoever is serving it"
            );
        }

        assert!(
            !path.exists(),
            "the path is removed when the listener drops"
        );
    }

    #[test]
    fn a_malformed_endpoint_is_refused_before_anything_is_bound() {
        assert!(SocketListener::bind("").is_err());
        assert!(
            SocketListener::bind("127.0.0.1:0").is_err(),
            "the scheme is required"
        );
        assert!(
            SocketListener::bind("unix:relative/path").is_err(),
            "a Unix endpoint must be absolute"
        );
    }
}
