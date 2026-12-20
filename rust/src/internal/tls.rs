// HTTPS: the TLS layer between the TCP socket and our HTTP/1.1 connection (and hyper, for an
// upgrade). In Node.js this is the node:https module, which comes with the runtime. Here it's
// built on rustls.
//
// We use rustls' "unbuffered" API, where the buffers belong to us instead of to rustls. rustls'
// usual API keeps a buffer of at least 4KB for every connection for as long as it's open, and
// copies what goes out into buffers of its own, one per record. Here a connection only has a
// buffer while there's something in it, taken from the worker's spare ones, so a connection
// that waits for its next request keeps nothing but rustls' own state (its keys).
//
// When to read and write is the same as for the plain connections:
// - One read takes everything the client sent off the socket.
// - What's encrypted waits until the connection flushes (after it handled what came in with
//   one read), and goes out with one write: the responses, and the handshake too.

use std::cell::RefCell;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};

use hyper::rt::{ReadBuf, ReadBufCursor};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::UnbufferedServerConnection;
use rustls::unbuffered::{
    ConnectionState, EncodeError, EncryptError, InsufficientSizeError, UnbufferedStatus,
};
use rustls::ServerConfig;

use crate::internal::types::HttpsOptions;

// rustls can work with more than one crypto library, and a program has to settle on one of
// them. In Node.js the TLS library comes with the runtime, so an app never has to choose.
// Here Cpeak makes that choice for the whole program: ring, the one its own HTTPS server
// uses. The other crates of your app that use rustls (an HTTP client, a database client, a
// Redis client, ...) then work without anyone picking one for them.
//
// If your app picked one before Cpeak got to it, that one stays.
pub(crate) fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

// What an HTTPS server keeps of its options: the certificate and the key, read once
pub(crate) type ResolvedHttpsConfig = Arc<ServerConfig>;

pub(crate) fn resolve_https_options(
    options: HttpsOptions,
    prefer_aes_128: bool,
) -> ResolvedHttpsConfig {
    read_https_options(&options, prefer_aes_128)
        .unwrap_or_else(|error| panic!("[cpeak] Invalid https options: {error}"))
}

fn read_https_options(
    options: &HttpsOptions,
    prefer_aes_128: bool,
) -> Result<ResolvedHttpsConfig, String> {
    let certificates = CertificateDer::pem_slice_iter(options.cert.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cert can't be read ({error})"))?;
    if certificates.is_empty() {
        return Err("cert has no certificate in it (it has to be in the PEM format)".to_string());
    }
    let key = PrivateKeyDer::from_pem_slice(options.key.as_bytes())
        .map_err(|error| format!("key can't be read ({error}). It has to be in the PEM format."))?;

    let mut provider = rustls::crypto::ring::default_provider();
    if prefer_aes_128 {
        // AES-128-GCM first, for TLS 1.3 and for TLS 1.2 with either kind of certificate (the order
        // of the others stays)
        use rustls::CipherSuite;
        provider.cipher_suites.sort_by_key(|suite| {
            !matches!(
                suite.suite(),
                CipherSuite::TLS13_AES_128_GCM_SHA256
                    | CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
                    | CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
            )
        });
    }
    let provider = Arc::new(provider);
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .map_err(|error| format!("cert and key can't be used ({error})"))?;
    // What we speak once the connection is encrypted
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    // Our order of the ciphers instead of the client's
    config.ignore_client_order = prefer_aes_128;

    Ok(Arc::new(config))
}

// The size of the buffers a connection reads the encrypted data into and encrypts into: a
// little more than the largest TLS record there is (16KB of data plus its framing), so one
// always fits
const BUFFER_SIZE: usize = 16 * 1024 + 2048;

// How many spare buffers a worker keeps, and how big one can be to be kept
const MAX_SPARE_BUFFERS: usize = 32;
const MAX_SPARE_BUFFER_SIZE: usize = 128 * 1024;

// How much one write encrypts: 4 full records. What is left of a bigger piece comes with the next
// writes.
const MAX_ENCRYPTED_AT_ONCE: usize = 64 * 1024;

// Handshake messages can be bigger than a record, but not bigger than this
const MAX_INCOMING: usize = 64 * 1024 + BUFFER_SIZE;

// The spare buffers of a worker thread. Unlike h1.rs' they're kept filled with zeros (rustls
// writes into initialized memory), which is done once per buffer and not once per use.
thread_local! {
    static SPARE_BUFFERS: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

fn take_buffer() -> Vec<u8> {
    SPARE_BUFFERS
        .try_with(|spare| spare.borrow_mut().pop())
        .ok()
        .flatten()
        .unwrap_or_else(|| vec![0; BUFFER_SIZE])
}

fn give_back(buffer: Vec<u8>) {
    if buffer.is_empty() || buffer.len() > MAX_SPARE_BUFFER_SIZE {
        return;
    }
    let _ = SPARE_BUFFERS.try_with(|spare| {
        let mut spare = spare.borrow_mut();
        if spare.len() < MAX_SPARE_BUFFERS {
            spare.push(buffer);
        }
    });
}

// A buffer that holds data in buffer[start..end], and that goes back to the spare ones once
// it's empty. buffer.len() is all of it (zeros where there's no data).
#[derive(Default)]
struct Buffer {
    buffer: Vec<u8>,
    start: usize,
    end: usize,
}

impl Buffer {
    fn is_empty(&self) -> bool {
        self.start == self.end
    }

    fn data(&self) -> &[u8] {
        &self.buffer[self.start..self.end]
    }

    // At least `size` bytes of room after the data
    fn room(&mut self, size: usize) -> &mut [u8] {
        if self.buffer.is_empty() {
            self.buffer = take_buffer();
        }
        if self.buffer.len() - self.end < size {
            if self.start > 0 {
                self.buffer.copy_within(self.start..self.end, 0);
                self.end -= self.start;
                self.start = 0;
            }
            if self.buffer.len() - self.end < size {
                let grown = (self.end + size).max(self.buffer.len() * 2);
                self.buffer.resize(grown, 0);
            }
        }
        &mut self.buffer[self.end..]
    }

    fn filled(&mut self, size: usize) {
        self.end += size;
    }

    fn consume(&mut self, size: usize) {
        self.start += size;
        if self.start >= self.end {
            self.release();
        }
    }

    fn release(&mut self) {
        self.start = 0;
        self.end = 0;
        give_back(std::mem::take(&mut self.buffer));
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.release();
    }
}

fn tls_error(error: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

// A connection over TLS, as our HTTP/1.1 connection (and hyper) sees it: what they read from
// it is decrypted, and what they write to it gets encrypted
pub(crate) struct TlsSocket<T> {
    socket: T,
    tls: Box<UnbufferedServerConnection>,
    // What came off the socket and rustls hasn't taken in yet
    incoming: Buffer,
    // What rustls decrypted and wasn't read yet
    plaintext: Buffer,
    // What's encrypted and waits to go out
    outgoing: Buffer,
    // The client is done sending (a close_notify, or the end of the TCP stream)
    ended: bool,
    said_goodbye: bool,
}

// What rustls needs before it can go on
enum Needs {
    // More of what the client sends
    Incoming,
    // Nothing: it can encrypt (the handshake is done), and what it decrypted is in `plaintext`
    Nothing,
}

impl<T: hyper::rt::Read + hyper::rt::Write + Unpin> TlsSocket<T> {
    pub(crate) fn new(socket: T, config: &ResolvedHttpsConfig) -> io::Result<Self> {
        let tls = UnbufferedServerConnection::new(config.clone()).map_err(io::Error::other)?;
        Ok(Self {
            socket,
            tls: Box::new(tls),
            incoming: Buffer::default(),
            plaintext: Buffer::default(),
            outgoing: Buffer::default(),
            ended: false,
            said_goodbye: false,
        })
    }

    // Lets rustls take in what came from the client, until it needs more or can encrypt.
    // `encrypt` is called with the data to encrypt once it can, and gives back how much of it
    // it encrypted. What rustls decrypts goes straight into `read` (the reader's own buffer),
    // for as long as it fits there and nothing waits in `plaintext` before it: one copy fewer
    // than going through `plaintext`.
    fn process(
        &mut self,
        mut encrypt: Option<&[u8]>,
        mut read: Option<&mut ReadBufCursor<'_>>,
    ) -> io::Result<(Needs, usize)> {
        loop {
            let Self {
                tls,
                incoming,
                plaintext,
                outgoing,
                ended,
                ..
            } = self;
            let data = &mut incoming.buffer[incoming.start..incoming.end];
            let UnbufferedStatus { mut discard, state } = tls.process_tls_records(data);
            let mut done = None;
            match state.map_err(tls_error)? {
                ConnectionState::ReadTraffic(mut traffic) => {
                    while let Some(record) = traffic.next_record() {
                        let record = record.map_err(tls_error)?;
                        discard += record.discard;
                        let payload = record.payload;
                        match read.as_deref_mut() {
                            Some(read)
                                if plaintext.is_empty() && payload.len() <= read.remaining() =>
                            {
                                read.put_slice(payload)
                            }
                            _ => {
                                let room = plaintext.room(payload.len());
                                room[..payload.len()].copy_from_slice(payload);
                                plaintext.filled(payload.len());
                            }
                        }
                    }
                }
                ConnectionState::EncodeTlsData(mut encode) => {
                    let mut size = BUFFER_SIZE;
                    loop {
                        match encode.encode(outgoing.room(size)) {
                            Ok(written) => {
                                outgoing.filled(written);
                                break;
                            }
                            Err(EncodeError::InsufficientSize(InsufficientSizeError {
                                required_size,
                            })) => size = required_size,
                            Err(error) => return Err(tls_error(error)),
                        }
                    }
                }
                // It's in `outgoing`, which goes out when the connection flushes
                ConnectionState::TransmitTlsData(transmit) => transmit.done(),
                ConnectionState::BlockedHandshake => done = Some((Needs::Incoming, 0)),
                ConnectionState::WriteTraffic(mut traffic) => {
                    let mut encrypted = 0;
                    if let Some(data) = encrypt.take() {
                        // Every record adds a header and a tag (and a byte for its type)
                        let mut size = data.len() + (data.len() / (16 * 1024) + 1) * 64;
                        loop {
                            match traffic.encrypt(data, outgoing.room(size)) {
                                Ok(written) => {
                                    outgoing.filled(written);
                                    break;
                                }
                                Err(EncryptError::InsufficientSize(InsufficientSizeError {
                                    required_size,
                                })) => size = required_size,
                                Err(error) => return Err(tls_error(error)),
                            }
                        }
                        encrypted = data.len();
                    }
                    done = Some((Needs::Nothing, encrypted));
                }
                ConnectionState::PeerClosed | ConnectionState::Closed => {
                    *ended = true;
                    done = Some((Needs::Nothing, 0));
                }
                // We don't accept early data, so there is none
                _ => done = Some((Needs::Incoming, 0)),
            }
            incoming.consume(discard);
            if let Some(done) = done {
                return Ok(done);
            }
        }
    }

    // Reads what the socket has. Ready(Ok(false)) when the client is done sending.
    fn poll_read_socket(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        if self.incoming.end - self.incoming.start >= MAX_INCOMING {
            return Poll::Ready(Err(tls_error(io::Error::other("a TLS message is too big"))));
        }
        let room = self.incoming.room(4096);
        let mut buffer = ReadBuf::new(room);
        let result = Pin::new(&mut self.socket).poll_read(cx, buffer.unfilled());
        let read = buffer.filled().len();
        match result {
            Poll::Ready(Ok(())) => {
                self.incoming.filled(read);
                if self.incoming.is_empty() {
                    self.incoming.release();
                }
                Poll::Ready(Ok(read > 0))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => {
                // Nothing came: a connection that waits keeps no buffer
                if self.incoming.is_empty() {
                    self.incoming.release();
                }
                Poll::Pending
            }
        }
    }

    // Send what's encrypted. If the client can't take it all right now, the socket wakes the
    // connection up once it can.
    fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.outgoing.is_empty() {
            let written = ready!(Pin::new(&mut self.socket).poll_write(cx, self.outgoing.data()))?;
            if written == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.outgoing.consume(written);
        }
        Poll::Ready(Ok(()))
    }
}

impl<T: hyper::rt::Read + hyper::rt::Write + Unpin> hyper::rt::Read for TlsSocket<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if !this.plaintext.is_empty() {
                let size = this.plaintext.data().len().min(buf.remaining());
                buf.put_slice(&this.plaintext.data()[..size]);
                this.plaintext.consume(size);
                return Poll::Ready(Ok(()));
            }
            // Reading nothing is how the connection learns that the client is done
            if this.ended || buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            let room = buf.remaining();
            let (needs, _) = this.process(None, Some(&mut buf))?;
            if buf.remaining() < room {
                // Decrypted right into the reader's buffer (and maybe more into `plaintext`,
                // for the next read)
                return Poll::Ready(Ok(()));
            }
            if !this.plaintext.is_empty() || this.ended {
                continue;
            }
            if matches!(needs, Needs::Incoming) && !this.outgoing.is_empty() {
                // The handshake has something to say before the client says more
                if let Poll::Ready(Err(error)) = this.poll_send(cx) {
                    return Poll::Ready(Err(error));
                }
            }
            if !ready!(this.poll_read_socket(cx))? {
                this.ended = true;
            }
        }
    }
}

impl<T: hyper::rt::Read + hyper::rt::Write + Unpin> hyper::rt::Write for TlsSocket<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        // Don't let what waits to go out grow without end when the client is slow
        if this.outgoing.data().len() >= MAX_SPARE_BUFFER_SIZE {
            ready!(this.poll_send(cx))?;
        }
        // A part of it at a time. All of a big body at once would be in memory a second time,
        // encrypted, for as long as the client takes to download it.
        let buf = &buf[..buf.len().min(MAX_ENCRYPTED_AT_ONCE)];
        match this.process(Some(buf), None)? {
            (Needs::Nothing, written) if written > 0 => Poll::Ready(Ok(written)),
            // The handshake isn't done, which can't be once the client sent a request
            _ => Poll::Ready(Err(io::ErrorKind::NotConnected.into())),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_send(cx)
    }

    // Tell the client that this is the end (close_notify), so it knows that what it got is all
    // there was, and not a response that was cut short
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.said_goodbye {
            this.said_goodbye = true;
            let Self {
                tls,
                incoming,
                outgoing,
                ..
            } = this;
            let data = &mut incoming.buffer[incoming.start..incoming.end];
            let UnbufferedStatus { discard, state } = tls.process_tls_records(data);
            if let Ok(ConnectionState::WriteTraffic(mut traffic)) = state {
                if let Ok(written) = traffic.queue_close_notify(outgoing.room(64)) {
                    outgoing.filled(written);
                }
            }
            incoming.consume(discard);
        }
        ready!(this.poll_send(cx))?;
        Pin::new(&mut this.socket).poll_shutdown(cx)
    }
}
