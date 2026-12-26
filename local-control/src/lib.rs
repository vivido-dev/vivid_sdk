//! Owner-authenticated native streams for bounded local application control.
//!
//! Migrated from Vivido `src/polling/transport.rs` under its Apache-2.0 license.
//! This transport carries application control, independently of the Vivid wire protocol.

// Rust guideline compliant 2026-10-07

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

/// Waits for TCP input without applying a destructive Winsock receive timeout.
///
/// Returns false on timeout. Readiness may also indicate closure or an error;
/// the caller must read the stream to distinguish these cases. Other readers
/// can consume readiness before the caller reads.
///
/// # Errors
/// Returns the native error if Winsock cannot poll the stream.
#[cfg(windows)]
pub fn wait_tcp_readable(stream: &std::net::TcpStream, timeout: Duration) -> io::Result<bool> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        POLLRDNORM, WSAGetLastError, WSAPOLLFD, WSAPoll,
    };
    let mut socket = WSAPOLLFD {
        fd: stream.as_raw_socket() as _,
        events: POLLRDNORM,
        revents: 0,
    };
    let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: the borrowed stream keeps its initialized socket live; the
    // one-element poll array remains writable throughout the synchronous call.
    match unsafe { WSAPoll(&mut socket, 1, millis) } {
        0 => Ok(false),
        -1 => {
            // SAFETY: this only reads the calling thread's Winsock error state.
            Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
        }
        _ => Ok(true),
    }
}

#[cfg(unix)]
mod platform {
    use std::fs;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    use super::*;

    /// An owner-restricted listener for local automation connections.
    pub struct LocalListener(UnixListener);

    impl LocalListener {
        /// Bind an owner-restricted local automation endpoint.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if the endpoint cannot be created or secured for this process owner.
        pub fn bind(endpoint: &Path) -> io::Result<Self> {
            let socket = UnixListener::bind(endpoint)?;
            let result = fs::set_permissions(endpoint, fs::Permissions::from_mode(0o600))
                .and_then(|()| socket.set_nonblocking(true));
            if let Err(error) = result {
                drop(socket);
                let _ = fs::remove_file(endpoint);
                return Err(error);
            }
            Ok(Self(socket))
        }

        /// Accept one connection after checking the peer's process owner.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if accepting the transport or validating its peer owner fails.
        pub fn accept(&self) -> io::Result<LocalStream> {
            let (stream, _) = self.0.accept()?;
            require_peer_owner(&stream)?;
            Ok(LocalStream(stream))
        }

        /// Accepts a same-owner connection within a bounded wait.
        ///
        /// # Errors
        /// Returns `TimedOut` when no connection arrives, or a native transport error.
        pub fn accept_timeout(&self, timeout: Duration) -> io::Result<LocalStream> {
            self.0.set_nonblocking(true)?;
            let end = std::time::Instant::now()
                .checked_add(timeout)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "accept timeout overflow")
                })?;
            loop {
                match self.accept() {
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        let remaining = end.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() {
                            return Err(io::ErrorKind::TimedOut.into());
                        }
                        std::thread::sleep(remaining.min(Duration::from_millis(5)));
                    }
                    result => return result,
                }
            }
        }

        /// Change whether local transport operations block.
        ///
        /// # Errors
        ///
        /// Returns the operating system error if the transport mode cannot be changed.
        pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
            self.0.set_nonblocking(on)
        }
    }

    impl AsRawFd for LocalListener {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }

    impl AsFd for LocalListener {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.0.as_fd()
        }
    }

    /// Waits for input or closure on a Unix stream without changing kernel socket timeouts.
    ///
    /// # Errors
    /// Returns the poll error, including an interrupted wait.
    pub fn wait_unix_readable(stream: &UnixStream, timeout: Duration) -> io::Result<bool> {
        let mut descriptor = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = i32::try_from(timeout.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX);
        // SAFETY: descriptor is a writable pollfd and stream keeps the descriptor live.
        match unsafe { libc::poll(&raw mut descriptor, 1, ms) } {
            -1 => Err(io::Error::last_os_error()),
            0 => Ok(false),
            _ => Ok(true),
        }
    }

    /// A local automation connection with blocking reads and explicit shutdown.
    pub struct LocalStream(UnixStream);

    impl LocalStream {
        /// Connect to a local automation endpoint.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if the endpoint is unavailable or the connection cannot be established.
        pub fn connect(endpoint: &Path) -> io::Result<Self> {
            let stream = UnixStream::connect(endpoint)?;
            require_peer_owner(&stream)?;
            Ok(Self(stream))
        }

        /// Clone this transport handle while preserving its underlying connection.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if the operating system cannot duplicate the transport handle.
        pub fn try_clone(&self) -> io::Result<Self> {
            self.0.try_clone().map(Self)
        }

        /// Change whether local transport operations block.
        ///
        /// # Errors
        ///
        /// Returns the operating system error if the transport mode cannot be changed.
        pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
            self.0.set_nonblocking(on)
        }

        /// Sets a blocking read timeout.
        ///
        /// # Errors
        /// Returns an operating-system error when the timeout cannot be installed.
        pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.0.set_read_timeout(timeout)
        }

        /// Set the maximum time a blocking transport write may wait.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if the operating system rejects the requested timeout.
        pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.0.set_write_timeout(timeout)
        }

        /// Shut down both directions of the connection.
        ///
        /// # Errors
        ///
        /// Returns the operating system error if the transport cannot be shut down.
        pub fn shutdown(&self) -> io::Result<()> {
            self.0.shutdown(std::net::Shutdown::Both)
        }

        /// Creates a connected local stream pair.
        ///
        /// # Errors
        /// Returns an I/O error if a connected local transport pair cannot be created.
        pub fn pair() -> io::Result<(Self, Self)> {
            let (left, right) = UnixStream::pair()?;
            Ok((Self(left), Self(right)))
        }
    }

    impl Read for LocalStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.read(buffer)
        }
    }

    impl AsRawFd for LocalStream {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }

    impl Write for LocalStream {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0.write(buffer)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    /// Refuse a peer that is not the effective user running this process.
    ///
    /// # Errors
    /// Returns an error when credentials cannot be read or the effective owners differ.
    pub fn require_peer_owner(stream: &UnixStream) -> io::Result<()> {
        let peer = peer_uid(stream.as_raw_fd())?;
        // SAFETY: geteuid has no preconditions.
        let owner = unsafe { libc::geteuid() };
        if peer != owner {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("IPC socket peer uid {peer} is not owner uid {owner}"),
            ));
        }
        Ok(())
    }

    /// Reads the effective user ID of a connected Unix socket's peer.
    ///
    /// The caller retains ownership of the descriptor and must keep the socket
    /// open throughout the query to identify the intended connection.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the kernel cannot identify the peer.
    pub fn peer_uid(fd: RawFd) -> io::Result<u32> {
        #[cfg(target_os = "linux")]
        {
            let mut credential = libc::ucred {
                pid: 0,
                uid: 0,
                gid: 0,
            };
            let size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            let mut length = size;
            // SAFETY: the kernel validates fd and writes at most length bytes to credential.
            let result = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&raw mut credential).cast(),
                    &raw mut length,
                )
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
            if length != size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incomplete socket peer credentials",
                ));
            }
            Ok(credential.uid)
        }

        #[cfg(not(target_os = "linux"))]
        {
            let mut uid: libc::uid_t = 0;
            let mut gid: libc::gid_t = 0;
            // SAFETY: getpeereid validates fd and both output pointers are writable.
            let result = unsafe { libc::getpeereid(fd, &raw mut uid, &raw mut gid) };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(uid)
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NO_DATA,
        ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED,
        ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
        GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::*;

    /// Named-pipe listener with an already-created first instance, preventing endpoint races.
    pub struct LocalListener {
        endpoint: Vec<u16>,
        security: Arc<SecurityDescriptor>,
        pending: Mutex<Option<OwnedHandle>>,
    }

    impl LocalListener {
        /// Bind an owner-restricted local automation endpoint.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if the endpoint cannot be created or secured for this process owner.
        pub fn bind(endpoint: &Path) -> io::Result<Self> {
            let endpoint = wide_path(endpoint)?;
            let security = Arc::new(SecurityDescriptor::for_current_user()?);
            let pending = create_pipe(&endpoint, &security, true)?;
            Ok(Self {
                endpoint,
                security,
                pending: Mutex::new(Some(pending)),
            })
        }

        /// Accept one connection after checking the peer's process owner.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if accepting the transport or validating its peer owner fails.
        pub fn accept(&self) -> io::Result<LocalStream> {
            self.accept_with_timeout(None)
        }

        /// Accepts a same-owner connection within a bounded wait.
        ///
        /// # Errors
        /// Returns `TimedOut` when no connection arrives, or a native transport error.
        pub fn accept_timeout(&self, timeout: Duration) -> io::Result<LocalStream> {
            self.accept_with_timeout(Some(timeout))
        }

        fn accept_with_timeout(&self, timeout: Option<Duration>) -> io::Result<LocalStream> {
            let connected = {
                let mut slot = self
                    .pending
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let connected = slot
                    .take()
                    .ok_or_else(|| io::Error::other("missing pipe"))?;
                let event =
                    // SAFETY: Null name and security pointers select defaults; the returned event is checked and owned by the guard.
                    OwnedHandle::new(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;
                let mut overlapped = OVERLAPPED {
                    hEvent: event.raw(),
                    ..OVERLAPPED::default()
                };
                // SAFETY: The pipe and event handles are owned here; the OVERLAPPED storage remains live until completion is awaited.
                let result = unsafe { ConnectNamedPipe(connected.raw(), &mut overlapped) };
                if result == 0 {
                    match last_error_code() {
                        ERROR_PIPE_CONNECTED => {}
                        ERROR_IO_PENDING => {
                            let mut transferred = 0;
                            if let Err(error) =
                                complete_io(connected.raw(), &overlapped, &mut transferred, timeout)
                            {
                                // A client can connect after cancellation completes.
                                // Preserve it for the next ConnectNamedPipe, which
                                // reports ERROR_PIPE_CONNECTED in that case.
                                *slot = Some(connected);
                                return Err(error);
                            }
                        }
                        ERROR_NO_DATA => {
                            // SAFETY: The previous client already closed before
                            // accept. No new client can attach until this reset.
                            unsafe { DisconnectNamedPipe(connected.raw()) };
                            *slot = Some(connected);
                            return Err(io::ErrorKind::Interrupted.into());
                        }
                        _ => {
                            *slot = Some(connected);
                            return Err(io::Error::last_os_error());
                        }
                    }
                }
                *slot = Some(create_pipe(&self.endpoint, &self.security, false)?);
                connected
            };
            require_pipe_client_owner(connected.raw())?;
            Ok(LocalStream::from_handle(connected, true))
        }

        /// Accepts a compatibility hint for a dedicated Windows accept thread.
        ///
        /// Windows accepts remain blocking; use `accept_timeout` for bounded waits.
        ///
        /// # Errors
        ///
        /// Returns the operating system error if the transport mode cannot be changed.
        pub fn set_nonblocking(&self, _on: bool) -> io::Result<()> {
            Ok(())
        }
    }

    /// Owner-authenticated Windows named-pipe connection for local automation.
    pub struct LocalStream {
        handle: Arc<OwnedHandle>,
        server_end: bool,
        write_timeout: Arc<Mutex<Option<Duration>>>,
        read_timeout: Arc<Mutex<Option<Duration>>>,
        // Serialize operation admission with shutdown, including future clone I/O.
        closed: Arc<Mutex<bool>>,
    }

    impl LocalStream {
        fn from_handle(handle: OwnedHandle, server_end: bool) -> Self {
            Self {
                handle: Arc::new(handle),
                server_end,
                write_timeout: Arc::new(Mutex::new(None)),
                read_timeout: Arc::new(Mutex::new(None)),
                closed: Arc::new(Mutex::new(false)),
            }
        }

        /// Connect to a local automation endpoint.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if the endpoint is unavailable or the connection cannot be established.
        pub fn connect(endpoint: &Path) -> io::Result<Self> {
            let endpoint = wide_path(endpoint)?;
            let deadline = Instant::now() + Duration::from_secs(3);
            let handle = loop {
                // SAFETY: The endpoint is NUL-terminated and the returned handle is checked.
                let raw = unsafe {
                    CreateFileW(
                        endpoint.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        ptr::null(),
                        OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED,
                        ptr::null_mut(),
                    )
                };
                match OwnedHandle::new(raw) {
                    Ok(handle) => break handle,
                    Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {}
                    Err(error) => return Err(error),
                }
                // WaitNamedPipe does not reserve an instance. A competing client can take
                // it first, so retry CreateFile with the same overall deadline.
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let millis = u32::try_from(remaining.as_millis()).unwrap_or(3_000).max(1);
                // SAFETY: The endpoint buffer stays live through the synchronous wait.
                if unsafe { WaitNamedPipeW(endpoint.as_ptr(), millis) } == 0 {
                    return Err(io::Error::last_os_error());
                }
            };
            require_pipe_server_owner(handle.raw())?;
            Ok(Self::from_handle(handle, false))
        }

        /// Clone this transport handle while preserving its underlying connection.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if the operating system cannot duplicate the transport handle.
        pub fn try_clone(&self) -> io::Result<Self> {
            Ok(Self {
                handle: self.handle.clone(),
                server_end: self.server_end,
                write_timeout: self.write_timeout.clone(),
                read_timeout: self.read_timeout.clone(),
                closed: self.closed.clone(),
            })
        }

        /// Accepts a compatibility hint for a dedicated Windows connection thread.
        ///
        /// Windows streams remain blocking; use read/write timeouts for bounded waits.
        ///
        /// # Errors
        /// Returns an operating-system error if the transport mode cannot be configured.
        pub fn set_nonblocking(&self, _on: bool) -> io::Result<()> {
            Ok(())
        }

        /// Sets a blocking read timeout shared by clones.
        ///
        /// # Errors
        /// Returns an operating-system error if the timeout cannot be installed.
        pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            *self
                .read_timeout
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = timeout;
            Ok(())
        }

        /// Set the maximum time a blocking transport write may wait.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if the operating system rejects the requested timeout.
        pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            *self
                .write_timeout
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = timeout;
            Ok(())
        }

        /// Process ID of the owner-side named-pipe server.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if the connected pipe cannot identify its server.
        pub fn server_process_id(&self) -> io::Result<u32> {
            let mut pid = 0;
            // SAFETY: The connected pipe handle is live and the PID output is an initialized writable local.
            if unsafe { GetNamedPipeServerProcessId(self.handle.raw(), &mut pid) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(pid)
        }

        /// Process ID of the owner-checked named-pipe client.
        ///
        /// # Errors
        ///
        /// Returns an I/O error if this pipe cannot identify its client.
        pub fn client_process_id(&self) -> io::Result<u32> {
            pipe_client_process_id(self.handle.raw())
        }

        /// Shut down both directions of the connection.
        ///
        /// # Errors
        ///
        /// Returns the operating system error if the transport cannot be shut down.
        pub fn shutdown(&self) -> io::Result<()> {
            let mut closed = self
                .closed
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *closed = true;
            // SAFETY: The pipe is live; cancellation is followed by a completion wait before any OVERLAPPED storage is released.
            unsafe {
                CancelIoEx(self.handle.raw(), ptr::null());
                if self.server_end {
                    DisconnectNamedPipe(self.handle.raw());
                }
            }
            Ok(())
        }

        /// Create a connected, owner-authenticated named-pipe pair.
        /// # Errors
        ///
        /// Returns an I/O error if a connected local transport pair cannot be created.
        pub fn pair() -> io::Result<(Self, Self)> {
            use std::sync::atomic::{AtomicU64, Ordering};

            static NEXT_PAIR: AtomicU64 = AtomicU64::new(1);
            let endpoint = std::path::PathBuf::from(format!(
                r"\\.\pipe\vivid-local-pair-{}-{}",
                std::process::id(),
                NEXT_PAIR
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| value
                        .checked_add(1))
                    .map_err(|_| io::Error::other("local pair IDs exhausted"))?
            ));
            let listener = LocalListener::bind(&endpoint)?;
            let connector = std::thread::spawn(move || LocalStream::connect(&endpoint));
            let server = listener.accept_timeout(Duration::from_secs(3));
            let client = connector
                .join()
                .map_err(|_| io::Error::other("named-pipe connector panicked"))??;
            Ok((client, server?))
        }
    }

    impl Read for LocalStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if buffer.is_empty() {
                return Ok(0);
            }
            // SAFETY: Null name and security pointers select defaults; the returned event is checked and owned by the guard.
            let event = OwnedHandle::new(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;
            let mut overlapped = OVERLAPPED {
                hEvent: event.raw(),
                ..OVERLAPPED::default()
            };
            let mut transferred = 0;
            let closed = self
                .closed
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if *closed {
                return Ok(0);
            }
            // SAFETY: The mutable slice bounds the native write and remains exclusively borrowed until the overlapped operation completes.
            let result = unsafe {
                ReadFile(
                    self.handle.raw(),
                    buffer.as_mut_ptr(),
                    u32::try_from(buffer.len()).unwrap_or(u32::MAX),
                    &mut transferred,
                    &mut overlapped,
                )
            };
            if result == 0 && last_error_code() != ERROR_IO_PENDING {
                return pipe_read_error();
            }
            drop(closed);
            if result == 0 {
                let timeout = *self
                    .read_timeout
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if let Err(error) =
                    complete_io(self.handle.raw(), &overlapped, &mut transferred, timeout)
                {
                    return match error.raw_os_error().map(|code| code as u32) {
                        Some(
                            ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_OPERATION_ABORTED,
                        ) => Ok(0),
                        _ => Err(error),
                    };
                }
            }
            Ok(transferred as usize)
        }
    }

    impl Write for LocalStream {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            if buffer.is_empty() {
                return Ok(0);
            }
            // SAFETY: Null name and security pointers select defaults; the returned event is checked and owned by the guard.
            let event = OwnedHandle::new(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;
            let mut overlapped = OVERLAPPED {
                hEvent: event.raw(),
                ..OVERLAPPED::default()
            };
            let mut transferred = 0;
            let closed = self
                .closed
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if *closed {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            // SAFETY: The slice remains live through the write; the owned event and OVERLAPPED are retained through completion or cancellation.
            let result = unsafe {
                WriteFile(
                    self.handle.raw(),
                    buffer.as_ptr(),
                    u32::try_from(buffer.len()).unwrap_or(u32::MAX),
                    &mut transferred,
                    &mut overlapped,
                )
            };
            if result == 0 && last_error_code() != ERROR_IO_PENDING {
                return Err(pipe_write_error());
            }
            drop(closed);
            if result == 0 {
                let timeout = *self
                    .write_timeout
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                complete_io(self.handle.raw(), &overlapped, &mut transferred, timeout)?;
            }
            Ok(transferred as usize)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn complete_io(
        handle: HANDLE,
        operation: &OVERLAPPED,
        transferred: &mut u32,
        timeout: Option<Duration>,
    ) -> io::Result<()> {
        // SAFETY: Each caller owns a pending operation, live event and handle, and
        // retains its borrowed buffer and OVERLAPPED until this function returns.
        let completed = unsafe {
            if let Some(timeout) = timeout {
                GetOverlappedResultEx(
                    handle,
                    operation,
                    transferred,
                    u32::try_from(timeout.as_millis())
                        .unwrap_or(u32::MAX - 1)
                        .min(u32::MAX - 1),
                    0,
                )
            } else {
                GetOverlappedResult(handle, operation, transferred, 1)
            }
        };
        if completed != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        let timed_out = matches!(
            error.raw_os_error().map(|code| code as u32),
            Some(WAIT_TIMEOUT | ERROR_IO_INCOMPLETE | ERROR_SEM_TIMEOUT)
        );
        // SAFETY: Cancellation targets this exact pending operation. Its storage
        // and buffer stay live through the blocking completion wait, including
        // completion racing the timeout. Successful raced I/O retains its byte count.
        let finished = unsafe {
            CancelIoEx(handle, operation);
            GetOverlappedResult(handle, operation, transferred, 1)
        };
        if finished != 0 {
            return Ok(());
        }
        Err(if timed_out {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "local transport operation timed out",
            )
        } else {
            error
        })
    }

    fn create_pipe(
        endpoint: &[u16],
        security: &SecurityDescriptor,
        first: bool,
    ) -> io::Result<OwnedHandle> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: security.pointer.cast(),
            bInheritHandle: 0,
        };
        let first_flag = if first {
            windows_sys::Win32::Storage::FileSystem::FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
        // SAFETY: The endpoint is NUL-terminated and the immutable security descriptor remains alive through this call; the returned handle is checked.
        let handle = unsafe {
            CreateNamedPipeW(
                endpoint.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | first_flag,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                &attributes,
            )
        };
        OwnedHandle::new(handle)
    }

    /// Adapted from vvmux's shipping owner-only Windows named-pipe transport.
    struct SecurityDescriptor {
        pointer: PSECURITY_DESCRIPTOR,
    }

    // SAFETY: The descriptor is immutable after creation; its allocation is retained until the last Arc owner drops it.
    unsafe impl Send for SecurityDescriptor {}
    // SAFETY: The descriptor is immutable after creation; its allocation is retained until the last Arc owner drops it.
    unsafe impl Sync for SecurityDescriptor {}

    impl SecurityDescriptor {
        fn for_current_user() -> io::Result<Self> {
            let token = ProcessToken::current()?;
            let sid = token.sid_string()?;
            let sddl = wide_string(&format!("O:{sid}G:{sid}D:P(A;;GA;;;SY)(A;;GA;;;{sid})"))?;
            let mut pointer = ptr::null_mut();
            // SAFETY: The SDDL is NUL-terminated; the writable output receives an owned allocation freed with LocalFree.
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut pointer,
                    ptr::null_mut(),
                )
            } == 0
            {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self { pointer })
            }
        }
    }

    impl Drop for SecurityDescriptor {
        fn drop(&mut self) {
            // SAFETY: This pointer is an owned allocation returned by the matching Windows allocation API and is released once.
            unsafe { LocalFree(self.pointer.cast()) };
        }
    }

    struct OwnedHandle(HANDLE);

    // SAFETY: Windows kernel handles may be used across threads; shared ownership prevents closure during an operation.
    unsafe impl Send for OwnedHandle {}
    // SAFETY: Windows kernel handles may be used across threads; shared ownership prevents closure during an operation.
    unsafe impl Sync for OwnedHandle {}

    impl OwnedHandle {
        fn new(handle: HANDLE) -> io::Result<Self> {
            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self(handle))
            }
        }

        fn raw(&self) -> HANDLE {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: This scope owns the checked native handle and releases it exactly once after its final use.
            unsafe { CloseHandle(self.0) };
        }
    }

    fn last_error_code() -> u32 {
        io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or_default() as u32
    }

    fn pipe_read_error() -> io::Result<usize> {
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_OPERATION_ABORTED) => Ok(0),
            _ => Err(error),
        }
    }

    fn pipe_write_error() -> io::Error {
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_OPERATION_ABORTED) => {
                io::Error::new(io::ErrorKind::BrokenPipe, "named-pipe connection closed")
            }
            _ => error,
        }
    }

    struct ProcessToken {
        _token: OwnedHandle,
        buffer: Vec<usize>,
    }

    impl ProcessToken {
        fn current() -> io::Result<Self> {
            // SAFETY: The pseudo-handle is borrowed and never closed; the query takes no arguments.
            Self::from_process(unsafe { GetCurrentProcess() })
        }

        fn for_pid(pid: u32) -> io::Result<Self> {
            // SAFETY: Only scalar access flags and a PID are supplied; the returned handle is checked before use.
            let process = OwnedHandle::new(unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)
            })?;
            Self::from_process(process.raw())
        }

        fn from_process(process: HANDLE) -> io::Result<Self> {
            let mut token = ptr::null_mut();
            // SAFETY: The process handle is live and the output receives a checked owned token handle.
            if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = OwnedHandle::new(token)?;
            let mut length = 0;
            // SAFETY: The token is live; a null sizing query or pointer-aligned buffer with the reported byte capacity bounds the native write.
            unsafe { GetTokenInformation(token.raw(), TokenUser, ptr::null_mut(), 0, &mut length) };
            if length == 0 {
                return Err(io::Error::last_os_error());
            }
            if length < std::mem::size_of::<TOKEN_USER>() as u32 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "short token information",
                ));
            }
            // TOKEN_USER contains pointers and requires pointer-aligned backing storage.
            let mut buffer = vec![0usize; (length as usize).div_ceil(std::mem::size_of::<usize>())];
            // SAFETY: The token is live; a null sizing query or pointer-aligned buffer with the reported byte capacity bounds the native write.
            if unsafe {
                GetTokenInformation(
                    token.raw(),
                    TokenUser,
                    buffer.as_mut_ptr().cast(),
                    length,
                    &mut length,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                _token: token,
                buffer,
            })
        }

        fn sid(&self) -> *mut core::ffi::c_void {
            // SAFETY: GetTokenInformation filled the buffer with one TOKEN_USER.
            unsafe { (*(self.buffer.as_ptr().cast::<TOKEN_USER>())).User.Sid }
        }

        fn sid_string(&self) -> io::Result<String> {
            let mut string = ptr::null_mut();
            // SAFETY: The SID points inside the retained token buffer; the output receives an owned NUL-terminated UTF-16 allocation.
            if unsafe { ConvertSidToStringSidW(self.sid(), &mut string) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut length = 0;
            // SAFETY: ConvertSidToStringSidW guarantees a NUL-terminated allocation which remains owned until LocalFree below.
            unsafe {
                while *string.add(length) != 0 {
                    length += 1;
                }
            }
            // SAFETY: The scan found the terminator within the Windows-owned SID string, which remains live for this slice.
            let result = String::from_utf16(unsafe { std::slice::from_raw_parts(string, length) })
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "user SID is not UTF-16"));
            // SAFETY: This pointer is an owned allocation returned by the matching Windows allocation API and is released once.
            unsafe { LocalFree(string.cast()) };
            result
        }
    }

    fn pipe_client_process_id(handle: HANDLE) -> io::Result<u32> {
        let mut pid = 0;
        // SAFETY: The connected pipe handle is live and the PID output is an initialized writable local.
        if unsafe { GetNamedPipeClientProcessId(handle, &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(pid)
    }

    fn require_pipe_client_owner(handle: HANDLE) -> io::Result<()> {
        require_process_owner(pipe_client_process_id(handle)?)
    }

    fn require_pipe_server_owner(handle: HANDLE) -> io::Result<()> {
        let mut pid = 0;
        // SAFETY: The connected pipe handle is live and the PID output is an initialized writable local.
        if unsafe { GetNamedPipeServerProcessId(handle, &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        require_process_owner(pid)
    }

    fn require_process_owner(pid: u32) -> io::Result<()> {
        let current = ProcessToken::current()?;
        let peer = ProcessToken::for_pid(pid)?;
        // SAFETY: Both SID pointers refer to TOKEN_USER data in live retained token buffers.
        if unsafe { EqualSid(current.sid(), peer.sid()) } == 0 {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "named-pipe peer belongs to a different Windows user",
            ))
        } else {
            Ok(())
        }
    }

    fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
        let value: Vec<u16> = path.as_os_str().encode_wide().collect();
        if value.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pipe name contains NUL",
            ));
        }
        Ok(value.into_iter().chain(std::iter::once(0)).collect())
    }

    fn wide_string(value: &str) -> io::Result<Vec<u16>> {
        if value.encode_utf16().any(|unit| unit == 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows string contains NUL",
            ));
        }
        Ok(value.encode_utf16().chain(std::iter::once(0)).collect())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn concurrent_clients_connect_to_the_same_owner() {
            let endpoint = Path::new(r"\\.\pipe").join(format!(
                "vivid-local-control-concurrent-{}",
                std::process::id()
            ));
            let listener = LocalListener::bind(&endpoint).unwrap();
            const CLIENTS: u8 = 12;
            let timeout = Duration::from_secs(3);
            let barrier = std::sync::Barrier::new(usize::from(CLIENTS) + 1);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    for _ in 0..CLIENTS {
                        let mut stream = listener.accept_timeout(timeout).unwrap();
                        stream.set_read_timeout(Some(timeout)).unwrap();
                        let mut byte = [0];
                        stream.read_exact(&mut byte).unwrap();
                        stream.write_all(&byte).unwrap();
                    }
                });
                for value in 0..CLIENTS {
                    let (endpoint, barrier) = (&endpoint, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        let mut stream = LocalStream::connect(endpoint).unwrap();
                        stream.set_read_timeout(Some(timeout)).unwrap();
                        stream.write_all(&[value]).unwrap();
                        let mut reply = [0];
                        stream.read_exact(&mut reply).unwrap();
                        assert_eq!(reply, [value]);
                    });
                }
            });
        }

        #[test]
        fn timed_out_write_retires_pending_io_before_releasing_its_buffer() {
            for timeout in [Duration::ZERO, Duration::from_millis(1)] {
                let (mut writer, peer) = LocalStream::pair().unwrap();
                writer.set_write_timeout(Some(timeout)).unwrap();
                // Exceed the pipe's 64 KiB capacity while the peer never drains it.
                let buffer = vec![0x5a; 8 * 1024 * 1024];
                let error = writer.write(&buffer).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::TimedOut);
                drop(buffer);
                writer.shutdown().unwrap();
                drop(peer);
            }
        }
    }
}

pub use platform::{LocalListener, LocalStream};
#[cfg(unix)]
pub use platform::{peer_uid, require_peer_owner, wait_unix_readable};

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for LocalListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalListener").finish_non_exhaustive()
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for LocalStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalStream").finish_non_exhaustive()
    }
}
