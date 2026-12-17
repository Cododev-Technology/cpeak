// The bodies exchanged with other crates: the request's (RequestBody), and any body given to
// res.send_response() (HttpResponseBody).

use std::any::Any;
use std::error::Error;
use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use bytes::{Buf, Bytes};
use http_body::{Body as HttpBody, Frame, SizeHint};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::BodyExt;
use hyper::body::Incoming;

pub(crate) type BoxError = Box<dyn Error + Send + Sync>;

// The body of a request, read by req.chunk(). It's the body coming off the connection, or one
// that a tower layer put in its place (like a body with a size limit).
pub struct RequestBody {
    kind: Kind,
}

enum Kind {
    Incoming(Incoming),
    Other(UnsyncBoxBody<Bytes, BoxError>),
    // The whole body, which came in with the head of the request (see h1.rs)
    Full(Bytes),
    // The body, as our connection reads it off the socket (see h1.rs)
    Connection(ConnectionBody),
    // No body, or all of it was read
    Done,
}

impl RequestBody {
    pub(crate) fn incoming(incoming: Incoming) -> Self {
        Self {
            kind: Kind::Incoming(incoming),
        }
    }

    pub(crate) fn full(body: Bytes) -> Self {
        if body.is_empty() {
            return Self::empty();
        }
        Self {
            kind: Kind::Full(body),
        }
    }

    pub(crate) fn connection(channel: Arc<BodyChannel>) -> Self {
        Self {
            kind: Kind::Connection(ConnectionBody(channel)),
        }
    }

    // A body without anything in it
    pub fn empty() -> Self {
        Self { kind: Kind::Done }
    }

    // Any other body, to put in place of the one the request came with
    pub fn new<B>(body: B) -> Self
    where
        B: HttpBody + Send + 'static,
        B::Data: Buf,
        B::Error: Into<BoxError>,
    {
        // Not wrapped again if it's one already
        let mut body = Some(body);
        if let Some(ours) = (&mut body as &mut dyn Any).downcast_mut::<Option<RequestBody>>() {
            if let Some(ours) = ours.take() {
                return ours;
            }
        }
        let Some(body) = body else {
            return Self::empty();
        };
        let body = body
            .map_frame(|frame| frame.map_data(|mut data| data.copy_to_bytes(data.remaining())))
            .map_err(Into::into);
        Self {
            kind: Kind::Other(body.boxed_unsync()),
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        matches!(self.kind, Kind::Done)
    }

    pub(crate) fn set_done(&mut self) {
        self.kind = Kind::Done;
    }
}

impl Default for RequestBody {
    fn default() -> Self {
        Self::empty()
    }
}

impl HttpBody for RequestBody {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BodyError>>> {
        let this = self.get_mut();
        if let Kind::Full(body) = &mut this.kind {
            let body = std::mem::take(body);
            this.kind = Kind::Done;
            return Poll::Ready(Some(Ok(Frame::data(body))));
        }
        match &mut this.kind {
            Kind::Incoming(incoming) => Pin::new(incoming)
                .poll_frame(cx)
                .map_err(|error| BodyError(ErrorKind::Hyper(error))),
            Kind::Other(body) => Pin::new(body)
                .poll_frame(cx)
                .map_err(|error| BodyError(ErrorKind::Other(error))),
            Kind::Full(_) => Poll::Ready(None),
            Kind::Connection(body) => body
                .0
                .poll_chunk(cx)
                .map(|chunk| chunk.map(|chunk| chunk.map(Frame::data)))
                .map_err(|error| BodyError(ErrorKind::Connection(ConnectionError(error)))),
            Kind::Done => Poll::Ready(None),
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.kind {
            Kind::Incoming(incoming) => incoming.is_end_stream(),
            Kind::Other(body) => body.is_end_stream(),
            Kind::Full(_) => false,
            Kind::Connection(body) => body.0.is_end_stream(),
            Kind::Done => true,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.kind {
            Kind::Incoming(incoming) => incoming.size_hint(),
            Kind::Other(body) => body.size_hint(),
            Kind::Full(body) => SizeHint::with_exact(body.len() as u64),
            Kind::Connection(body) => body.0.size_hint(),
            Kind::Done => SizeHint::with_exact(0),
        }
    }
}

impl fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RequestBody")
    }
}

// Why a request body couldn't be read: the error of hyper, or of the body a tower layer put in,
// with its message and source() unchanged
pub struct BodyError(ErrorKind);

enum ErrorKind {
    Hyper(hyper::Error),
    Connection(ConnectionError),
    Other(BoxError),
}

impl BodyError {
    fn inner(&self) -> &(dyn Error + 'static) {
        match &self.0 {
            ErrorKind::Hyper(error) => error,
            ErrorKind::Connection(error) => error,
            ErrorKind::Other(error) => error.as_ref(),
        }
    }
}

// Why our connection couldn't read a body (like hyper's error, the cause is its source(): an
// io::Error that is InvalidData for a broken body, and UnexpectedEof for a body cut short)
#[derive(Debug)]
pub(crate) struct ConnectionError(io::Error);

impl fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "error reading a body from connection: {}", self.0)
    }
}

impl Error for ConnectionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

// The way between a request's body and our connection (h1.rs). The connection puts the next
// chunk in when the body asks for one, so a body that nobody reads stays in the socket.
//
// The body is Send (other crates move it to other threads), so this has a lock. It's only ever
// taken by the worker's thread and whoever reads the body, one after the other, so it's never
// waited on.
#[derive(Default)]
pub(crate) struct BodyChannel {
    state: Mutex<ChannelState>,
}

#[derive(Default)]
struct ChannelState {
    chunk: Option<Bytes>,
    // Some(Ok) once the body has ended, Some(Err) when it couldn't be read
    end: Option<io::Result<()>>,
    // The body asked for a chunk, and the connection hasn't put one in yet
    wanted: bool,
    // The body was dropped before its end
    reader_gone: bool,
    // How much of the body is left, when the request said (Content-Length)
    remaining: Option<u64>,
    reader: Option<Waker>,
    connection: Option<Waker>,
}

impl BodyChannel {
    pub(crate) fn new(remaining: Option<u64>) -> Self {
        Self {
            state: Mutex::new(ChannelState {
                remaining,
                ..Default::default()
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ChannelState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn poll_chunk(&self, cx: &mut Context<'_>) -> Poll<Option<io::Result<Bytes>>> {
        let mut state = self.lock();
        if let Some(chunk) = state.chunk.take() {
            if let Some(remaining) = &mut state.remaining {
                *remaining = remaining.saturating_sub(chunk.len() as u64);
            }
            return Poll::Ready(Some(Ok(chunk)));
        }
        match state.end.take() {
            Some(Ok(())) => {
                state.end = Some(Ok(()));
                return Poll::Ready(None);
            }
            Some(Err(error)) => {
                state.end = Some(Ok(()));
                return Poll::Ready(Some(Err(error)));
            }
            None => {}
        }
        state.wanted = true;
        set_waker(&mut state.reader, cx.waker());
        let connection = state.connection.take();
        drop(state);
        if let Some(connection) = connection {
            connection.wake();
        }
        Poll::Pending
    }

    fn is_end_stream(&self) -> bool {
        let state = self.lock();
        state.chunk.is_none() && state.end.is_some()
    }

    fn size_hint(&self) -> SizeHint {
        match self.lock().remaining {
            Some(remaining) => SizeHint::with_exact(remaining),
            None => SizeHint::default(),
        }
    }

    // For the connection: whether the body wants a chunk (and if not, the connection is woken up
    // once it does). None when the body was dropped before its end.
    pub(crate) fn wants_chunk(&self, connection: &Waker) -> Option<bool> {
        let mut state = self.lock();
        if state.reader_gone {
            return None;
        }
        if state.wanted && state.chunk.is_none() && state.end.is_none() {
            return Some(true);
        }
        set_waker(&mut state.connection, connection);
        Some(false)
    }

    // For the connection: whether the body was dropped before its end
    pub(crate) fn is_unwanted(&self) -> bool {
        self.lock().reader_gone
    }

    // For the connection: it's done with the body. A reader that still waits for a chunk gets
    // `end`, unless it was told how the body ended already.
    pub(crate) fn close(&self, end: io::Result<()>) {
        let mut state = self.lock();
        if state.end.is_some() {
            return;
        }
        state.end = Some(end);
        let reader = state.reader.take();
        drop(state);
        if let Some(reader) = reader {
            reader.wake();
        }
    }

    // For the connection: the next chunk (Ok(Some)), the end of the body (Ok(None)) or an error.
    // The reader is woken up, unless it's the connection's own task, which reads it next anyway.
    pub(crate) fn send(&self, chunk: io::Result<Option<Bytes>>, connection: &Waker) {
        let mut state = self.lock();
        state.wanted = false;
        match chunk {
            Ok(Some(chunk)) => state.chunk = Some(chunk),
            Ok(None) => state.end = Some(Ok(())),
            Err(error) => state.end = Some(Err(error)),
        }
        let reader = state.reader.take();
        drop(state);
        if let Some(reader) = reader {
            if !reader.will_wake(connection) {
                reader.wake();
            }
        }
    }
}

fn set_waker(slot: &mut Option<Waker>, waker: &Waker) {
    match slot {
        Some(kept) if kept.will_wake(waker) => {}
        _ => *slot = Some(waker.clone()),
    }
}

// The body as our connection reads it. Dropping it before its end tells the connection to throw
// the rest away.
struct ConnectionBody(Arc<BodyChannel>);

impl Drop for ConnectionBody {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        if state.end.is_none() {
            state.reader_gone = true;
        }
        let connection = state.connection.take();
        drop(state);
        if let Some(connection) = connection {
            connection.wake();
        }
    }
}

impl fmt::Display for BodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.inner(), f)
    }
}

impl fmt::Debug for BodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.inner(), f)
    }
}

impl Error for BodyError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.inner().source()
    }
}

// A body from another crate, on its way to hyper (res.send_response())
pub(crate) struct HttpResponseBody(Pin<Box<dyn HttpBody<Data = Bytes, Error = io::Error>>>);

impl HttpResponseBody {
    pub(crate) fn new<B>(body: B) -> Self
    where
        B: HttpBody + 'static,
        B::Data: Buf,
        B::Error: Into<BoxError>,
    {
        let body = body
            .map_frame(|frame| frame.map_data(|mut data| data.copy_to_bytes(data.remaining())))
            .map_err(|error| io::Error::other(error.into()));
        Self(Box::pin(body))
    }

    pub(crate) fn poll_frame(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        self.0.as_mut().poll_frame(cx)
    }

    pub(crate) fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    pub(crate) fn size_hint(&self) -> SizeHint {
        self.0.size_hint()
    }
}
