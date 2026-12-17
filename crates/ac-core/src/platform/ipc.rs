//! Cross-platform IPC transport: Unix domain sockets on Unix, Named Pipes on Windows.

use anyhow::Result;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::path::PathBuf;
use std::{
    path::Path,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, ReadHalf, WriteHalf};

pub type IpcReadHalf = ReadHalf<IpcStream>;
pub type IpcWriteHalf = WriteHalf<IpcStream>;

/// Split an [`IpcStream`] into independent read and write halves.
pub fn split_stream(stream: IpcStream) -> (IpcReadHalf, IpcWriteHalf) {
    tokio::io::split(stream)
}

/// Deterministically map an endpoint path to a Windows Named Pipe path.
///
/// Paths already starting with `\\.\pipe\` are returned verbatim; any other
/// path is hashed with SHA-256 so test/custom socket paths remain isolated.
pub fn endpoint_to_pipe_name(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw
        .as_bytes()
        .get(..9)
        .is_some_and(|b| b.eq_ignore_ascii_case(br"\\.\pipe\"))
    {
        return raw.into_owned();
    }
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!(r"\\.\pipe\agentcontroll-{hex}")
}

/// Unified async IPC stream over a Unix socket or Windows Named Pipe.
pub struct IpcStream {
    #[cfg(unix)]
    inner: tokio::net::UnixStream,
    #[cfg(windows)]
    inner: WindowsPipeStream,
}

#[cfg(windows)]
enum WindowsPipeStream {
    Server(tokio::net::windows::named_pipe::NamedPipeServer),
    Client(tokio::net::windows::named_pipe::NamedPipeClient),
}

impl IpcStream {
    /// Connect to a listening daemon IPC endpoint.
    pub async fn connect(endpoint: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            let stream = tokio::net::UnixStream::connect(endpoint).await?;
            Ok(Self { inner: stream })
        }
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ClientOptions;
            const ERROR_PIPE_BUSY: i32 = 231;

            let pipe_name = endpoint_to_pipe_name(endpoint);
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                match ClientOptions::new().open(&pipe_name) {
                    Ok(client) => {
                        return Ok(Self {
                            inner: WindowsPipeStream::Client(client),
                        });
                    }
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                        if tokio::time::Instant::now() >= deadline {
                            return Err(e);
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }

    /// Split into read and write halves.
    pub fn into_split(self) -> (IpcReadHalf, IpcWriteHalf) {
        split_stream(self)
    }
}

impl AsyncRead for IpcStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        #[cfg(unix)]
        {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
        #[cfg(windows)]
        {
            match &mut self.inner {
                WindowsPipeStream::Server(s) => Pin::new(s).poll_read(cx, buf),
                WindowsPipeStream::Client(c) => Pin::new(c).poll_read(cx, buf),
            }
        }
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        #[cfg(unix)]
        {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        #[cfg(windows)]
        {
            match &mut self.inner {
                WindowsPipeStream::Server(s) => Pin::new(s).poll_write(cx, buf),
                WindowsPipeStream::Client(c) => Pin::new(c).poll_write(cx, buf),
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        #[cfg(unix)]
        {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        #[cfg(windows)]
        {
            match &mut self.inner {
                WindowsPipeStream::Server(s) => Pin::new(s).poll_flush(cx),
                WindowsPipeStream::Client(c) => Pin::new(c).poll_flush(cx),
            }
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        #[cfg(unix)]
        {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
        #[cfg(windows)]
        {
            match &mut self.inner {
                WindowsPipeStream::Server(s) => Pin::new(s).poll_shutdown(cx),
                WindowsPipeStream::Client(c) => Pin::new(c).poll_shutdown(cx),
            }
        }
    }

    fn is_write_vectored(&self) -> bool {
        #[cfg(unix)]
        {
            self.inner.is_write_vectored()
        }
        #[cfg(windows)]
        {
            match &self.inner {
                WindowsPipeStream::Server(s) => s.is_write_vectored(),
                WindowsPipeStream::Client(c) => c.is_write_vectored(),
            }
        }
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        #[cfg(unix)]
        {
            Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
        }
        #[cfg(windows)]
        {
            match &mut self.inner {
                WindowsPipeStream::Server(s) => Pin::new(s).poll_write_vectored(cx, bufs),
                WindowsPipeStream::Client(c) => Pin::new(c).poll_write_vectored(cx, bufs),
            }
        }
    }
}

/// Cross-platform IPC listener (Unix socket listener on Unix, Named Pipe server on Windows).
pub struct IpcListener {
    #[cfg(unix)]
    listener: tokio::net::UnixListener,
    #[cfg(unix)]
    endpoint: PathBuf,
    #[cfg(unix)]
    socket_identity: (u64, u64),
    #[cfg(windows)]
    pipe_name: String,
    #[cfg(windows)]
    current_server: tokio::net::windows::named_pipe::NamedPipeServer,
}

impl IpcListener {
    /// Bind an IPC listener at `endpoint`, checking for live daemons first.
    pub fn bind(endpoint: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            use anyhow::Context;
            use std::os::unix::fs::MetadataExt;

            if endpoint.exists() {
                if std::os::unix::net::UnixStream::connect(endpoint).is_ok() {
                    anyhow::bail!(
                        "AgentControll daemon is already listening on {}",
                        endpoint.display()
                    );
                }
                std::fs::remove_file(endpoint)
                    .with_context(|| format!("removing stale IPC socket {}", endpoint.display()))?;
            }
            if let Some(parent) = endpoint.parent() {
                if !parent.as_os_str().is_empty() {
                    let created = !parent.exists();
                    std::fs::create_dir_all(parent)?;
                    if parent != std::env::temp_dir() {
                        if created {
                            crate::platform::paths::set_private_dir(parent)?;
                        } else {
                            let _ = crate::platform::paths::set_private_dir(parent);
                        }
                    }
                }
            }
            let listener = tokio::net::UnixListener::bind(endpoint)?;
            let metadata = std::fs::metadata(endpoint)?;
            let socket_identity = (metadata.dev(), metadata.ino());
            crate::platform::paths::set_private_file(endpoint)?;
            Ok(Self {
                listener,
                endpoint: endpoint.to_path_buf(),
                socket_identity,
            })
        }
        #[cfg(windows)]
        {
            use anyhow::Context;
            use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
            const ERROR_PIPE_BUSY: i32 = 231;

            let pipe_name = endpoint_to_pipe_name(endpoint);
            match ClientOptions::new().open(&pipe_name) {
                Ok(_) => {
                    anyhow::bail!("AgentControll daemon is already listening on {pipe_name}");
                }
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    anyhow::bail!("AgentControll daemon is already listening on {pipe_name}");
                }
                Err(_) => {}
            }
            let current_server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&pipe_name)
                .with_context(|| format!("creating named pipe {pipe_name}"))?;
            Ok(Self {
                pipe_name,
                current_server,
            })
        }
    }

    /// Accept the next incoming client connection.
    pub async fn accept(&mut self) -> std::io::Result<IpcStream> {
        #[cfg(unix)]
        {
            let (stream, _) = self.listener.accept().await?;
            Ok(IpcStream { inner: stream })
        }
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            const ERROR_NO_DATA: i32 = 232;

            loop {
                match self.current_server.connect().await {
                    Ok(()) => {
                        let next_server = ServerOptions::new().create(&self.pipe_name)?;
                        let connected = std::mem::replace(&mut self.current_server, next_server);
                        return Ok(IpcStream {
                            inner: WindowsPipeStream::Server(connected),
                        });
                    }
                    Err(e) if e.raw_os_error() == Some(ERROR_NO_DATA) => {
                        // A probe client connected and dropped before handshake; replace the
                        // pipe server instance before dropping the old one so the endpoint stays open.
                        self.current_server = ServerOptions::new().create(&self.pipe_name)?;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

#[cfg(unix)]
impl Drop for IpcListener {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(&self.endpoint)
            .map(|metadata| (metadata.dev(), metadata.ino()) == self.socket_identity)
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(&self.endpoint);
        }
    }
}

/// Probe whether an IPC endpoint appears to exist / be active without requiring a full handshake.
pub fn ipc_endpoint_probe_exists(endpoint: &Path) -> bool {
    #[cfg(unix)]
    {
        endpoint.exists()
    }
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        const ERROR_PIPE_BUSY: i32 = 231;
        let pipe_name = endpoint_to_pipe_name(endpoint);
        match ClientOptions::new().open(&pipe_name) {
            Ok(_) => true,
            Err(e) => e.raw_os_error() == Some(ERROR_PIPE_BUSY),
        }
    }
}

/// Remove a file-backed IPC endpoint during shutdown (no-op for Windows Named Pipes).
/// Returns `Ok(true)` if a socket file was removed, `Ok(false)` otherwise.
pub fn cleanup_ipc_endpoint(endpoint: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        if !endpoint.exists() {
            return Ok(false);
        }
        match std::fs::remove_file(endpoint) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = endpoint;
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[test]
    fn endpoint_to_pipe_name_preserves_pipe_paths_and_hashes_others() {
        let verbatim = Path::new(r"\\.\pipe\agentcontroll");
        assert_eq!(endpoint_to_pipe_name(verbatim), r"\\.\pipe\agentcontroll");

        let p1 = Path::new("/tmp/ac-test-1/agentcontrol.sock");
        let p2 = Path::new("/tmp/ac-test-2/agentcontrol.sock");
        let n1 = endpoint_to_pipe_name(p1);
        let n2 = endpoint_to_pipe_name(p2);

        assert!(n1.starts_with(r"\\.\pipe\agentcontroll-"));
        assert_eq!(n1, endpoint_to_pipe_name(p1));
        assert_ne!(n1, n2);
        let suffix = n1.strip_prefix(r"\\.\pipe\agentcontroll-").unwrap();
        assert_eq!(suffix.len(), 16);
        assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn endpoint_to_pipe_name_handles_multibyte_utf8_at_byte_9() {
        // Byte index 9 falls in the middle of the 2-byte UTF-8 char 'ä' (bytes 8..10).
        let utf8_path = Path::new("/tmp/abcä/agentcontrol.sock");
        let pipe = endpoint_to_pipe_name(utf8_path);
        assert!(pipe.starts_with(r"\\.\pipe\agentcontroll-"));
        assert_eq!(pipe, endpoint_to_pipe_name(utf8_path));

        // Short multi-byte path around boundary should not panic either.
        let short_utf8 = Path::new("äöü€");
        assert!(endpoint_to_pipe_name(short_utf8).starts_with(r"\\.\pipe\agentcontroll-"));

        // Case-insensitive verbatim pipe prefix still preserved.
        let upper_pipe = Path::new(r"\\.\PIPE\agentcontroll");
        assert_eq!(endpoint_to_pipe_name(upper_pipe), r"\\.\PIPE\agentcontroll");
    }

    #[tokio::test]
    async fn ipc_listener_stream_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir.path().join("roundtrip.sock");
        let mut listener = IpcListener::bind(&endpoint).unwrap();
        assert!(ipc_endpoint_probe_exists(&endpoint));

        let server = tokio::spawn(async move {
            let mut echoed = 0usize;
            while echoed < 2 {
                let stream = listener.accept().await.unwrap();
                let (r, mut w) = split_stream(stream);
                let mut lines = BufReader::new(r).lines();
                // Ignore empty probe connections (e.g. from ipc_endpoint_probe_exists on Windows).
                if let Some(line) = lines.next_line().await.unwrap() {
                    w.write_all(format!("echo:{line}\n").as_bytes())
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                    echoed += 1;
                }
            }
        });

        for msg in ["ping-1", "ping-2"] {
            let stream = IpcStream::connect(&endpoint).await.unwrap();
            let (r, mut w) = split_stream(stream);
            w.write_all(format!("{msg}\n").as_bytes()).await.unwrap();
            w.flush().await.unwrap();
            let mut lines = BufReader::new(r).lines();
            let reply = lines.next_line().await.unwrap().unwrap();
            assert_eq!(reply, format!("echo:{msg}"));
        }

        server.await.unwrap();
    }
}
