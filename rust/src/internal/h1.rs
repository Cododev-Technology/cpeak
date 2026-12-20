// Cpeak's own HTTP/1.1 connection: it reads the requests off the socket, hands them to the
// handlers, and writes their responses back. It does what hyper's HTTP/1.1 server did for us,
// for the requests that every app gets, and hands the rest (upgrades, like WebSockets) over to
// hyper (see server::serve_requests).
//
// Why our own: what a connection costs while it waits. hyper keeps an 8KB read buffer and an
// 8KB write buffer for every connection, for as long as it's open, so 10,000 idle keep-alive
// connections take 160MB. Here a connection only has a buffer while it has something in it:
// the read buffer is taken from the worker's spare ones when data comes in, and goes back once
// the request is read, and the same goes for the write buffer once the response is out. An idle
// connection is the socket and a few hundred bytes of state.
//
// It also does a bit less work per request than hyper does in our setup: the head of a request
// is copied once (the header values point into that copy), and the responses that come out of
// one read (pipelining) go out with one write.

use std::cell::RefCell;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Method, Response, StatusCode, Version};
use http_body::Frame;
use hyper::rt::{Read, ReadBuf, Write};

use crate::internal::body::{BodyChannel, RequestBody};
use crate::internal::header_maps;
use crate::internal::server::{
    handle_request, serve_requests, Handling, ResponseBody, ResponseSlot, Worker,
};
use crate::internal::string_maps;

// The most headers a request can have, and the biggest its head can be. Past those, the client
// gets a 431 Request Header Fields Too Large.
const MAX_HEADERS: usize = 100;
const MAX_HEAD_SIZE: usize = 64 * 1024;

// The size of the buffers the connections read into and write from
const BUFFER_SIZE: usize = 16 * 1024;

// Once this much of the responses is waiting in the write buffer, it goes out before more is
// added (a streamed body waits until the client takes it)
const WRITE_HIGH_WATER_MARK: usize = 64 * 1024;

// A piece of a body this big goes out as it is, after the write buffer, instead of being copied
// into it
const BIG_BODY: usize = 32 * 1024;

// How much of an unread request body we read and throw away after the response, before we
// give up on the connection and close it instead
const MAX_DISCARDED_BODY: u64 = 1024 * 1024;

// How long a chunk extension or the trailers of a chunked body can be
const MAX_CHUNK_EXTRAS: usize = 16 * 1024;

// The spare buffers of a worker thread
thread_local! {
    static SPARE_BUFFERS: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

// How many spare buffers a worker keeps, and how big one can be to be kept
const MAX_SPARE_BUFFERS: usize = 32;
const MAX_SPARE_BUFFER_SIZE: usize = 64 * 1024;

fn take_buffer() -> Vec<u8> {
    SPARE_BUFFERS
        .try_with(|spare| spare.borrow_mut().pop())
        .ok()
        .flatten()
        .unwrap_or_else(|| Vec::with_capacity(BUFFER_SIZE))
}

fn give_back(mut buffer: Vec<u8>) {
    if buffer.capacity() == 0 || buffer.capacity() > MAX_SPARE_BUFFER_SIZE {
        return;
    }
    buffer.clear();
    let _ = SPARE_BUFFERS.try_with(|spare| {
        let mut spare = spare.borrow_mut();
        if spare.len() < MAX_SPARE_BUFFERS {
            spare.push(buffer);
        }
    });
}

// The heads of the requests, and their bodies when they're small, are copied out of the read
// buffer into a chunk of memory that the worker's requests share, one after the other, instead
// of into an allocation each (two, for a head: its header values make it a shared buffer).
// A chunk is freed once nothing in it is used anymore, so a request that is still running
// keeps at most CHUNK_SIZE alive. So does an app that holds on to a header value or a small body
// itself, however small (the README says to keep a copy instead).
const CHUNK_SIZE: usize = 16 * 1024;
const MAX_IN_CHUNK: usize = 2048;

thread_local! {
    static CHUNK: RefCell<BytesMut> = RefCell::new(BytesMut::new());
}

fn copy_out(data: &[u8]) -> Bytes {
    if data.len() > MAX_IN_CHUNK {
        return Bytes::copy_from_slice(data);
    }
    CHUNK
        .try_with(|chunk| {
            let mut chunk = chunk.try_borrow_mut().ok()?;
            if chunk.capacity() < data.len() {
                *chunk = BytesMut::with_capacity(CHUNK_SIZE);
            }
            chunk.extend_from_slice(data);
            Some(chunk.split().freeze())
        })
        .ok()
        .flatten()
        .unwrap_or_else(|| Bytes::copy_from_slice(data))
}

// The Date header of the responses. The worker makes it again once a second (refresh_date(),
// from the same task that ticks its clock), so a response doesn't have to ask for the time.
thread_local! {
    static DATE: RefCell<Option<[u8; 29]>> = const { RefCell::new(None) };
}

pub(crate) fn refresh_date() {
    let formatted = httpdate::fmt_http_date(std::time::SystemTime::now());
    let _ = DATE.try_with(|date| {
        if let (Ok(formatted), Ok(mut date)) = (
            <[u8; 29]>::try_from(formatted.as_bytes()),
            date.try_borrow_mut(),
        ) {
            *date = Some(formatted);
        }
    });
}

fn write_date(out: &mut Vec<u8>) {
    let date = DATE.with(|date| *date.borrow());
    let date = match date {
        Some(date) => date,
        None => {
            refresh_date();
            DATE.with(|date| date.borrow().unwrap_or([b' '; 29]))
        }
    };
    out.extend_from_slice(b"date: ");
    out.extend_from_slice(&date);
    out.extend_from_slice(b"\r\n");
}

// How the body of a request is sent
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BodyLength {
    None,
    Known(u64),
    Chunked,
}

// The head of a request, parsed
struct Head {
    method: Method,
    url: String,
    version: Version,
    headers: HeaderMap,
    accept_encoding: String,
    body: BodyLength,
    keep_alive: bool,
    expect_continue: bool,
    // The client takes trailers (TE: trailers)
    takes_trailers: bool,
    upgrade: bool,
    // How many bytes the head took
    size: usize,
}

enum Parsed {
    Head(Head),
    // Not all of the head is here yet
    Partial,
    // The head is wrong, with the status to answer it with
    Invalid(u16),
}

fn parse_head(buffer: &[u8]) -> Parsed {
    // Left uninitialized: httparse writes the headers it finds, and the request sees only those
    // (setting all of them to empty first would write 3KB for every request)
    let mut raw_headers =
        [const { std::mem::MaybeUninit::<httparse::Header>::uninit() }; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut []);
    let size = match request.parse_with_uninit_headers(buffer, &mut raw_headers) {
        Ok(httparse::Status::Complete(size)) => size,
        Ok(httparse::Status::Partial) => {
            return if buffer.len() > MAX_HEAD_SIZE {
                Parsed::Invalid(431)
            } else {
                Parsed::Partial
            };
        }
        Err(httparse::Error::TooManyHeaders) => return Parsed::Invalid(431),
        Err(_) => return Parsed::Invalid(400),
    };
    if size > MAX_HEAD_SIZE {
        return Parsed::Invalid(431);
    }

    let (Some(method), Some(path), Some(version)) = (request.method, request.path, request.version)
    else {
        return Parsed::Invalid(400);
    };
    let Ok(method) = Method::from_bytes(method.as_bytes()) else {
        return Parsed::Invalid(400);
    };
    // The URL has to be one that http::Uri takes. The router gets it as it is here, and a tower
    // layer as a Uri: with one that Uri refuses, a layer that guards a path would look at another
    // path than the one that's routed. Parsing it makes a copy, so a path with nothing but bytes
    // that are always fine (the usual case) isn't parsed.
    let mut path = path;
    if !path.starts_with('/') || !path.bytes().all(is_plain_in_url) {
        if http::Uri::try_from(path).is_err() {
            return Parsed::Invalid(400);
        }
        // A fragment isn't for the server, and Uri leaves it out too
        path = path.split('#').next().unwrap_or(path);
    }
    let version = if version == 0 {
        Version::HTTP_10
    } else {
        Version::HTTP_11
    };

    // One copy of the head for all the header values to point into
    let head = copy_out(&buffer[..size]);
    let start = buffer.as_ptr() as usize;

    // A map that a request before this one gave back (see header_maps)
    let mut headers = header_maps::take();
    headers.reserve(request.headers.len());
    let mut accept_encoding = String::new();
    let mut content_length: Option<u64> = None;
    let mut transfer_encoding = false;
    let mut chunked = false;
    let mut close = false;
    let mut keep_alive_asked = false;
    let mut upgrade_asked = false;
    let mut has_upgrade = false;
    let mut expect_continue = false;
    let mut takes_trailers = false;

    for raw in request.headers.iter() {
        let Ok(name) = HeaderName::from_bytes(raw.name.as_bytes()) else {
            return Parsed::Invalid(400);
        };
        let offset = raw.value.as_ptr() as usize - start;
        let bytes = &buffer[offset..offset + raw.value.len()];

        if name == header::CONTENT_LENGTH {
            // A list of the same length ("10, 10") is the same length
            for part in bytes.split(|&byte| byte == b',') {
                let Some(length) = parse_length(part) else {
                    return Parsed::Invalid(400);
                };
                if content_length.is_some_and(|known| known != length) {
                    return Parsed::Invalid(400);
                }
                content_length = Some(length);
            }
        } else if name == header::TRANSFER_ENCODING {
            transfer_encoding = true;
            // chunked has to be the last of the encodings
            chunked = bytes
                .rsplit(|&byte| byte == b',')
                .next()
                .is_some_and(|last| trim(last).eq_ignore_ascii_case(b"chunked"));
        } else if name == header::CONNECTION {
            for token in bytes.split(|&byte| byte == b',') {
                let token = trim(token);
                if token.eq_ignore_ascii_case(b"close") {
                    close = true;
                } else if token.eq_ignore_ascii_case(b"keep-alive") {
                    keep_alive_asked = true;
                } else if token.eq_ignore_ascii_case(b"upgrade") {
                    upgrade_asked = true;
                }
            }
        } else if name == header::UPGRADE {
            has_upgrade = true;
        } else if name == header::EXPECT {
            expect_continue = trim(bytes).eq_ignore_ascii_case(b"100-continue");
        } else if name == header::TE {
            takes_trailers |= has_token(bytes, b"trailers");
        } else if name == header::ACCEPT_ENCODING && accept_encoding.is_empty() {
            accept_encoding = String::from_utf8_lossy(bytes).into_owned();
        }

        // SAFETY: httparse only lets through the bytes a header value can have
        let value = unsafe {
            HeaderValue::from_maybe_shared_unchecked(head.slice(offset..offset + raw.value.len()))
        };
        headers.append(name, value);
    }

    let body = if transfer_encoding {
        // A request whose length can't be told for sure (an encoding without chunked at the
        // end, chunked in HTTP/1.0, chunked next to a Content-Length) is the way requests get
        // smuggled past a proxy, so it's refused
        if !chunked || version == Version::HTTP_10 || content_length.is_some() {
            return Parsed::Invalid(400);
        }
        BodyLength::Chunked
    } else {
        match content_length {
            Some(0) | None => BodyLength::None,
            Some(length) => BodyLength::Known(length),
        }
    };

    let keep_alive = if version == Version::HTTP_11 {
        !close
    } else {
        keep_alive_asked && !close
    };

    Parsed::Head(Head {
        method,
        url: {
            // A string an earlier request gave back (see string_maps)
            let mut url = string_maps::take_string();
            url.push_str(path);
            url
        },
        version,
        headers,
        accept_encoding,
        body,
        keep_alive,
        expect_continue: expect_continue && version == Version::HTTP_11,
        takes_trailers,
        upgrade: upgrade_asked && has_upgrade,
        size,
    })
}

// The bytes that http::Uri takes anywhere in a path and a query string. It takes a few more, which
// depend on where they are, so a URL with any other byte is for Uri to decide on.
fn is_plain_in_url(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"/?&=-_.~%+,:;@!$'()*".contains(&byte)
}

fn parse_length(bytes: &[u8]) -> Option<u64> {
    let bytes = trim(bytes);
    if bytes.is_empty() || bytes.len() > 19 {
        return None;
    }
    let mut length: u64 = 0;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        length = length * 10 + u64::from(byte - b'0');
    }
    Some(length)
}

fn trim(mut bytes: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = bytes {
        bytes = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = bytes {
        bytes = rest;
    }
    bytes
}

// Reads a chunked body (Transfer-Encoding: chunked), a piece at a time
#[derive(Debug)]
enum Chunked {
    Size { size: u64, digits: u8 },
    // Spaces after the size
    SizeSpace { size: u64 },
    Extension { size: u64, seen: usize },
    SizeLf { size: u64 },
    Data { left: u64 },
    DataCr,
    DataLf,
    // At the start of a trailer line, or of the empty line at the end
    Trailer { seen: usize },
    TrailerName { seen: usize },
    TrailerValue { seen: usize },
    TrailerLf { seen: usize },
    EndLf,
    Done,
}

// A byte that the name of a header can have
fn is_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Chunked {
    // Takes what it can of `input`, and gives back how much it took and the data it found
    // (a range of `input`). Call again with the rest until it took everything or is done.
    fn decode(
        &mut self,
        input: &[u8],
        trailers: &mut Vec<u8>,
    ) -> io::Result<(usize, Option<(usize, usize)>)> {
        let mut at = 0;
        while at < input.len() {
            let byte = input[at];
            match self {
                Chunked::Size { size, digits } => {
                    match byte {
                        b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F' => {
                            if *digits >= 16 {
                                return Err(invalid("chunk size is too big"));
                            }
                            let digit = (byte as char).to_digit(16).unwrap_or(0) as u64;
                            *size = *size * 16 + digit;
                            *digits += 1;
                        }
                        _ if *digits == 0 => return Err(invalid("invalid chunk size")),
                        b' ' | b'\t' => *self = Chunked::SizeSpace { size: *size },
                        b';' => {
                            *self = Chunked::Extension {
                                size: *size,
                                seen: 0,
                            }
                        }
                        b'\r' => *self = Chunked::SizeLf { size: *size },
                        _ => return Err(invalid("invalid chunk size")),
                    }
                    at += 1;
                }
                Chunked::SizeSpace { size } => {
                    match byte {
                        b' ' | b'\t' => {}
                        b';' => {
                            *self = Chunked::Extension {
                                size: *size,
                                seen: 0,
                            }
                        }
                        b'\r' => *self = Chunked::SizeLf { size: *size },
                        _ => return Err(invalid("invalid chunk size")),
                    }
                    at += 1;
                }
                Chunked::Extension { size, seen } => {
                    match byte {
                        b'\r' => *self = Chunked::SizeLf { size: *size },
                        b'\n' => return Err(invalid("invalid chunk extension")),
                        _ => {
                            *seen += 1;
                            if *seen > MAX_CHUNK_EXTRAS {
                                return Err(invalid("chunk extensions are too long"));
                            }
                        }
                    }
                    at += 1;
                }
                Chunked::SizeLf { size } => {
                    if byte != b'\n' {
                        return Err(invalid("invalid chunk size line"));
                    }
                    *self = if *size == 0 {
                        Chunked::Trailer { seen: 0 }
                    } else {
                        Chunked::Data { left: *size }
                    };
                    at += 1;
                }
                Chunked::Data { left } => {
                    let take = (*left).min((input.len() - at) as u64) as usize;
                    *left -= take as u64;
                    if *left == 0 {
                        *self = Chunked::DataCr;
                    }
                    return Ok((at + take, Some((at, at + take))));
                }
                Chunked::DataCr => {
                    if byte != b'\r' {
                        return Err(invalid("invalid chunk end"));
                    }
                    *self = Chunked::DataLf;
                    at += 1;
                }
                Chunked::DataLf => {
                    if byte != b'\n' {
                        return Err(invalid("invalid chunk end"));
                    }
                    *self = Chunked::Size { size: 0, digits: 0 };
                    at += 1;
                }
                // Each trailer has to be a whole header line. If a line
                // could be anything, or end without its CR, the next request could pass for
                // trailers, and a proxy in front of us would disagree on where this one ends.
                Chunked::Trailer { seen } => {
                    if byte != b'\r' || !trailers.is_empty() {
                        trailers.push(byte);
                    }
                    *self = match byte {
                        b'\r' => Chunked::EndLf,
                        _ if is_token(byte) => Chunked::TrailerName { seen: *seen + 1 },
                        _ => return Err(invalid("invalid trailer")),
                    };
                    at += 1;
                }
                Chunked::TrailerName { seen } => {
                    trailers.push(byte);
                    *seen += 1;
                    if *seen > MAX_CHUNK_EXTRAS {
                        return Err(invalid("trailers are too long"));
                    }
                    match byte {
                        b':' => *self = Chunked::TrailerValue { seen: *seen },
                        _ if is_token(byte) => {}
                        _ => return Err(invalid("invalid trailer name")),
                    }
                    at += 1;
                }
                Chunked::TrailerValue { seen } => {
                    trailers.push(byte);
                    *seen += 1;
                    if *seen > MAX_CHUNK_EXTRAS {
                        return Err(invalid("trailers are too long"));
                    }
                    match byte {
                        b'\r' => *self = Chunked::TrailerLf { seen: *seen },
                        b'\t' => {}
                        _ if byte.is_ascii_control() => {
                            return Err(invalid("invalid trailer value"));
                        }
                        _ => {}
                    }
                    at += 1;
                }
                Chunked::TrailerLf { seen } => {
                    trailers.push(byte);
                    if byte != b'\n' {
                        return Err(invalid("invalid trailer end"));
                    }
                    *self = Chunked::Trailer { seen: *seen };
                    at += 1;
                }
                Chunked::EndLf => {
                    if !trailers.is_empty() {
                        trailers.push(byte);
                    }
                    if byte != b'\n' {
                        return Err(invalid("invalid chunked body end"));
                    }
                    *self = Chunked::Done;
                    return Ok((at + 1, None));
                }
                Chunked::Done => return Ok((at, None)),
            }
        }
        Ok((at, None))
    }

    fn is_done(&self) -> bool {
        matches!(self, Chunked::Done)
    }
}

// A chunked body that came in whole with the head of its request (the usual case for a small
// one): how many bytes of `input` it took, and its data. None when not all of it is here yet,
// or when it's invalid: the connection then reads it through a channel as usual, and finds out
// what's wrong with it there.
fn whole_chunked_body(input: &[u8]) -> Option<(usize, Bytes)> {
    let mut decoder = Chunked::Size { size: 0, digits: 0 };
    let mut at = 0;
    // The data of the first chunk, and all of it together once there is a second one
    let mut first: Option<(usize, usize)> = None;
    let mut joined: Vec<u8> = Vec::new();
    let mut trailers = Vec::new();
    while !decoder.is_done() {
        if at == input.len() {
            return None;
        }
        let (used, data) = decoder.decode(&input[at..], &mut trailers).ok()?;
        if let Some((start, end)) = data {
            let (start, end) = (at + start, at + end);
            match first {
                None => first = Some((start, end)),
                Some((first_start, first_end)) => {
                    if joined.is_empty() {
                        joined.extend_from_slice(&input[first_start..first_end]);
                    }
                    joined.extend_from_slice(&input[start..end]);
                }
            }
        }
        at += used;
    }
    // Trailers are delivered as a separate frame by the channel.
    if !trailers.is_empty() {
        return None;
    }
    let body = match first {
        _ if !joined.is_empty() => Bytes::from(joined),
        Some((start, end)) => copy_out(&input[start..end]),
        None => Bytes::new(),
    };
    Some((at, body))
}

// What's left to read of a request body
enum Decoder {
    Length(u64),
    Chunked(Chunked),
}

impl Decoder {
    fn is_done(&self) -> bool {
        match self {
            Decoder::Length(left) => *left == 0,
            Decoder::Chunked(chunked) => chunked.is_done(),
        }
    }

    // Takes the next piece of the body out of `input`: how much of it was used, and the data
    fn decode(
        &mut self,
        input: &[u8],
        trailers: &mut Vec<u8>,
    ) -> io::Result<(usize, Option<(usize, usize)>)> {
        match self {
            Decoder::Length(left) => {
                let take = (*left).min(input.len() as u64) as usize;
                *left -= take as u64;
                Ok((take, (take > 0).then_some((0, take))))
            }
            Decoder::Chunked(chunked) => chunked.decode(input, trailers),
        }
    }
}

// The body of the request in progress, while it's still coming in
struct InBody {
    channel: Arc<BodyChannel>,
    decoder: Decoder,
    trailers: Vec<u8>,
    // The body was dropped before its end: what's left is read and thrown away
    discarded: u64,
    sent_continue: bool,
    expect_continue: bool,
}

// Whoever reads the body can outlive the connection's interest in it (handlers that finish in a
// task of their own, when the client left or after their response), and nobody else would ever
// wake them up. So however the connection lets go of the body, they get its end.
impl Drop for InBody {
    fn drop(&mut self) {
        self.channel.close(if self.decoder.is_done() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the connection closed before the end of the body",
            ))
        });
    }
}

impl InBody {
    // The client waits for a 100 Continue, which it didn't get, before it sends the body
    fn is_on_hold(&self) -> bool {
        self.expect_continue && !self.sent_continue && !self.decoder.is_done()
    }
}

// How the body of a response goes out
enum Framing {
    // All of it is in the write buffer already, or there's none
    Done,
    Length(u64),
    // With the trailers that can go out at the end: those the response announced (its Trailer
    // header), when the client takes trailers
    Chunked(Vec<HeaderName>),
    // HTTP/1.0 without a length: the end of the connection is the end of the body
    UntilClose,
}

// The response of the request in progress
enum Out {
    // The handlers haven't sent the status and the headers yet
    WaitingHead,
    // Streaming the body
    Body(ResponseBody, Framing),
    Done,
}

struct Connection<T> {
    io: T,
    // What came off the socket and wasn't used yet: read[read_at..]
    read: Vec<u8>,
    read_at: usize,
    // What's waiting to go out: write[written..], and then big[big_written..] (followed by a
    // CRLF when it's a chunk of a chunked body)
    write: Vec<u8>,
    written: usize,
    big: Bytes,
    big_written: usize,
    big_crlf: bool,
    // The client is done sending
    read_closed: bool,
    keep_alive: bool,
    // The connection is closing: what's in the write buffer goes out, and then it closes
    closing: bool,

    // The request in progress
    handling: Option<Handling>,
    out: Out,
    in_body: Option<InBody>,
    is_head: bool,
    takes_trailers: bool,
    version: Version,
    slot: Rc<ResponseSlot>,
}

// What serving the connection ended with
enum End {
    Closed,
    // An upgrade: hyper takes the connection from the request that starts at read[read_at..]
    Upgrade,
}

pub(crate) async fn serve<T>(worker: Rc<Worker>, io: T, remote_address: SocketAddr)
where
    T: Read + Write + Unpin + Send + 'static,
{
    let id = worker.add_connection();
    let mut connection = Connection {
        io,
        read: Vec::new(),
        read_at: 0,
        write: Vec::new(),
        written: 0,
        big: Bytes::new(),
        big_written: 0,
        big_crlf: false,
        read_closed: false,
        keep_alive: true,
        closing: false,
        handling: None,
        out: Out::Done,
        in_body: None,
        is_head: false,
        takes_trailers: false,
        version: Version::HTTP_11,
        slot: Rc::new(ResponseSlot::new()),
    };

    let end =
        std::future::poll_fn(|cx| connection.poll_serve(cx, &worker, id, remote_address)).await;
    worker.remove_connection(id);

    match end {
        End::Closed => {
            // Anything left (a streamed body that hyper isn't sending anymore, the handlers)
            // goes now: the body stream finds out that the client is gone, and the handlers
            // finish in a task of their own
            connection.out = Out::Done;
            connection.handling = None;
            connection.in_body = None;
            let _ = std::future::poll_fn(|cx| Pin::new(&mut connection.io).poll_shutdown(cx)).await;
        }
        End::Upgrade => {
            let Connection {
                io, read, read_at, ..
            } = connection;
            let replay = Bytes::copy_from_slice(&read[read_at..]);
            give_back(read);
            // In a box: hyper's connection takes a few KB, which every connection would carry
            // if it were part of this one
            Box::pin(serve_requests(
                worker,
                Replay { replay, io },
                remote_address,
            ))
            .await;
        }
    }
}

impl<T: Read + Write + Unpin> Connection<T> {
    fn poll_serve(
        &mut self,
        cx: &mut Context<'_>,
        worker: &Rc<Worker>,
        id: usize,
        remote_address: SocketAddr,
    ) -> Poll<End> {
        loop {
            if self.closing {
                return self.poll_close(cx);
            }
            if self.handling.is_some() || !matches!(self.out, Out::Done) || self.in_body.is_some() {
                // A request in progress. When the server is closing, its response is the
                // connection's last one (and says so).
                if worker.closing.get() {
                    self.keep_alive = false;
                }
                match self.poll_request(cx) {
                    Poll::Pending => {
                        // Never wait with something unsent: the response to the request before
                        // this one (pipelining), or this one's while its body still comes in
                        if let Poll::Ready(Err(_)) = self.poll_flush(cx) {
                            return Poll::Ready(End::Closed);
                        }
                        // A client has as long to send a body that nobody wants as it has to send
                        // a head (and both together, when its next request comes after the body).
                        // Not closed right away, since closing while the client still sends can
                        // cost it the response.
                        if self.only_discards() && worker.waiting_for_head(id, cx) {
                            return Poll::Ready(End::Closed);
                        }
                        return Poll::Pending;
                    }
                    Poll::Ready(Err(())) => return self.poll_close(cx),
                    Poll::Ready(Ok(())) => {}
                }
                if !self.keep_alive {
                    return self.poll_close(cx);
                }
                continue;
            }

            // What waits to go out goes before the next request adds to it: a big body that
            // isn't in the write buffer, or responses to many pipelined requests
            if !self.big.is_empty() || self.write.len() - self.written >= WRITE_HIGH_WATER_MARK {
                match self.poll_flush(cx) {
                    Poll::Ready(Ok(())) => {}
                    Poll::Ready(Err(_)) => return Poll::Ready(End::Closed),
                    Poll::Pending => return Poll::Pending,
                }
            }

            if worker.closing.get() && self.read_at == self.read.len() {
                return self.poll_close(cx);
            }

            // The next request, if all of its head is here
            if self.read_at < self.read.len() {
                match parse_head(&self.read[self.read_at..]) {
                    Parsed::Head(head) => {
                        worker.got_head(id);
                        if head.upgrade || head.method == Method::CONNECT {
                            if self.poll_flush(cx).is_pending() {
                                return Poll::Pending;
                            }
                            return Poll::Ready(End::Upgrade);
                        }
                        self.start(worker, head, remote_address);
                        continue;
                    }
                    Parsed::Invalid(status) => {
                        self.write_error(status);
                        return self.poll_close(cx);
                    }
                    Parsed::Partial => {}
                }
            }

            // More of it has to come in first. What's ready to go out goes now (all the
            // responses to the requests that came in with one read go out together).
            match self.poll_flush(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(_)) => return Poll::Ready(End::Closed),
                Poll::Pending => return Poll::Pending,
            }
            if self.read_closed {
                return Poll::Ready(End::Closed);
            }
            if worker.waiting_for_head(id, cx) {
                // It took too long
                return Poll::Ready(End::Closed);
            }
            if self.read_at == self.read.len() {
                // Idle: the connection keeps no buffer while it waits
                self.release_read_buffer();
            }
            match self.poll_read_more(cx) {
                Poll::Ready(Ok(0)) => self.read_closed = true,
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(_)) => return Poll::Ready(End::Closed),
                Poll::Pending => {
                    // Over TLS, the handshake may have something to say
                    if let Poll::Ready(Err(_)) = Pin::new(&mut self.io).poll_flush(cx) {
                        return Poll::Ready(End::Closed);
                    }
                    return Poll::Pending;
                }
            }
        }
    }

    // The response is out, and all that's left of the request is a body that nobody wants
    fn only_discards(&self) -> bool {
        self.handling.is_none()
            && matches!(self.out, Out::Done)
            && self.big.is_empty()
            && self.written == self.write.len()
            && self
                .in_body
                .as_ref()
                .is_some_and(|in_body| in_body.channel.is_unwanted())
    }

    fn release_read_buffer(&mut self) {
        self.read_at = 0;
        if self.read.capacity() != 0 {
            give_back(std::mem::take(&mut self.read));
        }
    }

    // Reads what the socket has into the read buffer. Ok(0) when the client is done sending.
    fn poll_read_more(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if self.read_at == self.read.len() {
            self.read.clear();
            self.read_at = 0;
        }
        if self.read.capacity() == 0 {
            self.read = take_buffer();
        } else if self.read.capacity() - self.read.len() < BUFFER_SIZE / 4 {
            if self.read_at > 0 {
                self.read.drain(..self.read_at);
                self.read_at = 0;
            }
            if self.read.capacity() - self.read.len() < BUFFER_SIZE / 4 {
                self.read.reserve(self.read.capacity().max(BUFFER_SIZE));
            }
        }
        let filled = self.read.len();
        let spare = self.read.spare_capacity_mut();
        let mut buffer = ReadBuf::uninit(spare);
        match Pin::new(&mut self.io).poll_read(cx, buffer.unfilled()) {
            Poll::Ready(Ok(())) => {
                let read = buffer.filled().len();
                // SAFETY: the read filled that many bytes of the spare capacity
                unsafe { self.read.set_len(filled + read) };
                Poll::Ready(Ok(read))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => {
                // Nothing to read yet: a connection that waits keeps no buffer
                if self.read.is_empty() {
                    self.release_read_buffer();
                }
                Poll::Pending
            }
        }
    }

    // Sends what's in the write buffer, and the big body after it
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            while self.written < self.write.len() {
                match Pin::new(&mut self.io).poll_write(cx, &self.write[self.written..]) {
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                    Poll::Ready(Ok(written)) => self.written += written,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Pending => return Poll::Pending,
                }
            }
            if self.big.is_empty() {
                break;
            }
            while self.big_written < self.big.len() {
                match Pin::new(&mut self.io).poll_write(cx, &self.big[self.big_written..]) {
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                    Poll::Ready(Ok(written)) => self.big_written += written,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Pending => return Poll::Pending,
                }
            }
            self.big = Bytes::new();
            self.big_written = 0;
            if !std::mem::take(&mut self.big_crlf) {
                break;
            }
            self.write.clear();
            self.written = 0;
            self.write_buffer().extend_from_slice(b"\r\n");
        }
        if self.write.capacity() != 0 {
            self.written = 0;
            give_back(std::mem::take(&mut self.write));
        }
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<End> {
        self.closing = true;
        match self.poll_flush(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(_) => Poll::Ready(End::Closed),
        }
    }

    fn write_buffer(&mut self) -> &mut Vec<u8> {
        if self.write.capacity() == 0 {
            self.write = take_buffer();
        }
        &mut self.write
    }

    fn write_error(&mut self, status: u16) {
        let line: &[u8] = match status {
            431 => b"HTTP/1.1 431 Request Header Fields Too Large\r\n",
            _ => b"HTTP/1.1 400 Bad Request\r\n",
        };
        let out = self.write_buffer();
        out.extend_from_slice(line);
        out.extend_from_slice(b"content-length: 0\r\nconnection: close\r\n");
        write_date(out);
        out.extend_from_slice(b"\r\n");
        self.keep_alive = false;
    }

    // Sets a request up and starts its handlers
    fn start(&mut self, worker: &Rc<Worker>, head: Head, remote_address: SocketAddr) {
        self.read_at += head.size;
        self.keep_alive = head.keep_alive;
        self.is_head = head.method == Method::HEAD;
        self.takes_trailers = head.takes_trailers;
        self.version = head.version;

        // The body. When all of it came in with the head (the usual case for a small one),
        // the request gets it as it is. Otherwise it comes through a channel, read off the
        // socket as the handlers ask for it.
        let whole_chunked = match head.body {
            BodyLength::Chunked => whole_chunked_body(&self.read[self.read_at..]),
            _ => None,
        };
        let body = match head.body {
            BodyLength::None => RequestBody::empty(),
            BodyLength::Known(length) if (self.read.len() - self.read_at) as u64 >= length => {
                let end = self.read_at + length as usize;
                let body = copy_out(&self.read[self.read_at..end]);
                self.read_at = end;
                RequestBody::full(body)
            }
            BodyLength::Chunked if whole_chunked.is_some() => {
                let (size, body) = whole_chunked.unwrap_or_default();
                self.read_at += size;
                RequestBody::full(body)
            }
            length => {
                let (decoder, remaining) = match length {
                    BodyLength::Known(length) => (Decoder::Length(length), Some(length)),
                    _ => (Decoder::Chunked(Chunked::Size { size: 0, digits: 0 }), None),
                };
                let channel = Arc::new(BodyChannel::new(remaining));
                self.in_body = Some(InBody {
                    channel: channel.clone(),
                    decoder,
                    trailers: Vec::new(),
                    discarded: 0,
                    sent_continue: false,
                    expect_continue: head.expect_continue,
                });
                RequestBody::connection(channel)
            }
        };
        // Nothing else came with the request: the read buffer goes back to the worker's spare
        // ones right away, rather than wait with the connection for as long as the handlers
        // take (a request that waits on a timer or a database would keep 16KB the whole time)
        if self.read_at == self.read.len() {
            self.release_read_buffer();
        }

        let mut http = http::Request::new(body);
        *http.method_mut() = head.method;
        *http.version_mut() = head.version;
        *http.headers_mut() = head.headers;

        let handlers = handle_request(
            worker,
            &self.slot,
            http,
            head.url,
            head.accept_encoding,
            remote_address,
            // poll_body_in does it
            false,
        );
        self.handling = Some(Handling(Some(handlers), self.slot.clone()));
        self.out = Out::WaitingHead;
    }

    // Drives the request in progress: its handlers, its response and its body. Ready once
    // all of it is done, Err when the connection has to close right away.
    fn poll_request(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
        loop {
            let mut again = false;

            // The handlers run as part of the connection's task, until they're done
            if let Some(Handling(handlers @ Some(_), slot)) = &mut self.handling {
                slot.in_hypers_turn.set(true);
                let done = handlers
                    .as_mut()
                    .is_some_and(|handlers| handlers.as_mut().poll(cx).is_ready());
                slot.in_hypers_turn.set(false);
                if done {
                    // Done: nothing is left to finish in a task of its own (see Handling)
                    *handlers = None;
                    self.handling = None;
                }
            }

            // The status and the headers, as soon as the handlers send them
            if matches!(self.out, Out::WaitingHead) {
                match self.slot.poll_response(cx) {
                    Poll::Ready(Ok(response)) => {
                        self.write_head(response);
                        again = true;
                    }
                    // Destroyed: the connection closes without a response
                    Poll::Ready(Err(_)) => return Poll::Ready(Err(())),
                    Poll::Pending => {}
                }
            }

            // The rest of a streamed body
            if let Out::Body(..) = self.out {
                match self.poll_body_out(cx) {
                    Poll::Ready(Ok(())) => {}
                    Poll::Ready(Err(())) => return Poll::Ready(Err(())),
                    Poll::Pending => {}
                }
            }

            // All of the response is written, and the handlers keep going (after res.end()):
            // they do so in a task of their own, and the connection moves on. Not by dropping
            // the Handling: that's for a client that left, and the slot, which the next request
            // uses too, would take no more responses.
            if matches!(self.out, Out::Done) {
                if let Some(mut handling) = self.handling.take() {
                    handling.detach();
                }
            }

            // The request body, as the handlers ask for it
            if self.in_body.is_some() {
                match self.poll_body_in(cx) {
                    Poll::Ready(Ok(true)) => again = true,
                    Poll::Ready(Ok(false)) => {}
                    Poll::Ready(Err(())) => return Poll::Ready(Err(())),
                    Poll::Pending => {}
                }
            }

            if self.handling.is_none() && matches!(self.out, Out::Done) {
                if let Some(in_body) = &self.in_body {
                    // The handlers are done, and someone still has the body (or the rest of
                    // it is being thrown away): the next request comes after it
                    if !in_body.decoder.is_done() && !again {
                        return Poll::Pending;
                    }
                    if in_body.decoder.is_done() {
                        self.in_body = None;
                    } else {
                        continue;
                    }
                }
                return Poll::Ready(Ok(()));
            }
            if !again {
                return Poll::Pending;
            }
        }
    }

    // Puts the status line and the headers in the write buffer, with all of a body that's
    // already there
    fn write_head(&mut self, response: Response<ResponseBody>) {
        let (parts, body) = response.into_parts();
        let status = parts.status;
        let headers = parts.headers;

        let no_body = status.is_informational()
            || status == StatusCode::NO_CONTENT
            || status == StatusCode::NOT_MODIFIED;
        // The headers that decide how the response goes out, in one look at all of them (a
        // response has a few), instead of looking each one up
        let mut connection: Option<&HeaderValue> = None;
        let mut content_length: Option<&HeaderValue> = None;
        let mut has_date = false;
        for (name, value) in headers.iter() {
            if *name == header::CONNECTION {
                connection.get_or_insert(value);
            } else if *name == header::CONTENT_LENGTH {
                content_length.get_or_insert(value);
            } else if *name == header::DATE {
                has_date = true;
            }
        }
        let has_connection = connection.is_some();
        if connection.is_some_and(|value| has_token(value.as_bytes(), b"close")) {
            self.keep_alive = false;
        }
        let has_content_length = content_length.is_some();
        let content_length = content_length.and_then(|value| parse_length(value.as_bytes()));

        let full = match &body {
            ResponseBody::Full(body) => Some(body.as_ref().map_or(0, |body| body.len()) as u64),
            ResponseBody::Http(body) => body.size_hint().exact().filter(|_| body.is_end_stream()),
            ResponseBody::Stream(_) => None,
        };

        // What of the headers' own framing goes out, and what we write in its place. Our
        // Content-Length is written as it is, not made into a header value (which takes two
        // allocations) and put in the map.
        let mut skip_length = false;
        let mut skip_encoding = false;
        let mut length_line: Option<u64> = None;
        let mut chunked_line = false;
        let framing = if no_body {
            if status != StatusCode::NOT_MODIFIED {
                skip_length = true;
                skip_encoding = true;
            }
            Framing::Done
        } else if let Some(length) = full {
            skip_encoding = true;
            if !self.is_head || !has_content_length {
                skip_length = true;
                length_line = Some(length);
            }
            Framing::Done
        } else if let Some(length) = content_length {
            skip_encoding = true;
            Framing::Length(length)
        } else if let Some(length) = match &body {
            ResponseBody::Http(body) => body.size_hint().exact(),
            _ => None,
        } {
            skip_length = true;
            skip_encoding = true;
            length_line = Some(length);
            Framing::Length(length)
        } else if self.version == Version::HTTP_11 {
            skip_length = true;
            skip_encoding = true;
            chunked_line = true;
            Framing::Chunked(if self.takes_trailers {
                announced_trailers(&headers)
            } else {
                Vec::new()
            })
        } else {
            skip_length = true;
            skip_encoding = true;
            self.keep_alive = false;
            Framing::UntilClose
        };

        // A request body that the handlers didn't read gets thrown away after the response,
        // up to a limit (see poll_body_in). A Connection: close here saves the client from
        // sending the rest, when the limit is already passed.
        if let Some(in_body) = &self.in_body {
            // A client that waits for a 100 Continue gets this response instead, and may never
            // send the body (see poll_body_in)
            if in_body.is_on_hold() {
                self.keep_alive = false;
            }
            if let Decoder::Length(left) = in_body.decoder {
                if left > MAX_DISCARDED_BODY {
                    self.keep_alive = false;
                }
            }
        }

        let keep_alive = self.keep_alive;
        let version = self.version;
        let is_head = self.is_head;
        let out = self.write_buffer();
        write_status_line(out, status);
        for (name, value) in headers.iter() {
            if (skip_length && *name == header::CONTENT_LENGTH)
                || (skip_encoding && *name == header::TRANSFER_ENCODING)
                || (!keep_alive && *name == header::CONNECTION)
            {
                continue;
            }
            out.extend_from_slice(name.as_str().as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(value.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        if let Some(length) = length_line {
            out.extend_from_slice(b"content-length: ");
            out.extend_from_slice(itoa::Buffer::new().format(length).as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        if chunked_line {
            out.extend_from_slice(b"transfer-encoding: chunked\r\n");
        }
        if !keep_alive {
            out.extend_from_slice(b"connection: close\r\n");
        } else if !has_connection && version == Version::HTTP_10 {
            out.extend_from_slice(b"connection: keep-alive\r\n");
        }
        if !has_date {
            write_date(out);
        }
        out.extend_from_slice(b"\r\n");
        // The next response can have the map
        header_maps::give_back(headers);

        if is_head || no_body {
            self.out = Out::Done;
            return;
        }
        let mut body = body;
        if let ResponseBody::Full(full) = &mut body {
            if let Some(full) = full.take() {
                if full.len() >= BIG_BODY {
                    self.big = full;
                } else {
                    out.extend_from_slice(&full);
                }
            }
            self.out = Out::Done;
            return;
        }
        match framing {
            Framing::Done => self.out = Out::Done,
            framing => self.out = Out::Body(body, framing),
        }
    }

    // Writes the chunks of a streamed body as they come. Ready(Ok) once all of it is in the
    // write buffer, Pending while it waits for a chunk or for the client to take what's there.
    fn poll_body_out(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
        loop {
            if !self.big.is_empty() || self.write.len() - self.written >= WRITE_HIGH_WATER_MARK {
                match self.poll_flush(cx) {
                    Poll::Ready(Ok(())) => {}
                    Poll::Ready(Err(_)) => return Poll::Ready(Err(())),
                    Poll::Pending => return Poll::Pending,
                }
            }
            let Out::Body(body, framing) = &mut self.out else {
                return Poll::Ready(Ok(()));
            };
            let mut trailers = None;
            let frame = match body {
                ResponseBody::Stream(stream) => stream
                    .poll_next(cx)
                    .map(|chunk| chunk.map(|chunk| chunk.map(Some))),
                ResponseBody::Http(body) => body.poll_frame(cx).map(|frame| {
                    frame.map(|frame| {
                        frame.map(|frame| {
                            frame
                                .into_data()
                                .map_err(|frame| trailers = frame.into_trailers().ok())
                                .ok()
                        })
                    })
                }),
                ResponseBody::Full(body) => Poll::Ready(body.take().map(|body| Ok(Some(body)))),
            };
            match frame {
                Poll::Pending => {
                    // Send what's there while we wait for more
                    return match self.poll_flush(cx) {
                        Poll::Ready(Err(_)) => Poll::Ready(Err(())),
                        _ => Poll::Pending,
                    };
                }
                Poll::Ready(Some(Err(_))) => return Poll::Ready(Err(())),
                // Not data, so the trailers, which are the end of the body. There's only a place
                // for them in a chunked one.
                Poll::Ready(Some(Ok(None))) => {
                    if let (Framing::Chunked(announced), Some(trailers)) = (framing, trailers) {
                        let announced = std::mem::take(announced);
                        write_trailers(self.write_buffer(), &announced, &trailers);
                        self.out = Out::Done;
                        return Poll::Ready(Ok(()));
                    }
                }
                Poll::Ready(Some(Ok(Some(chunk)))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    let mut overflow = false;
                    let chunked = matches!(framing, Framing::Chunked(_));
                    let chunk = match framing {
                        Framing::Length(left) => {
                            // Never more than the Content-Length said
                            let take = (*left).min(chunk.len() as u64);
                            *left -= take;
                            overflow = take < chunk.len() as u64;
                            chunk.slice(..take as usize)
                        }
                        _ => chunk,
                    };
                    let big = chunk.len() >= BIG_BODY;
                    let out = self.write_buffer();
                    if chunked {
                        let mut size = [0u8; 16];
                        let size = hex(chunk.len(), &mut size);
                        out.extend_from_slice(size);
                        out.extend_from_slice(b"\r\n");
                        if big {
                            self.big = chunk;
                            self.big_crlf = true;
                        } else {
                            out.extend_from_slice(&chunk);
                            out.extend_from_slice(b"\r\n");
                        }
                    } else if big {
                        self.big = chunk;
                    } else {
                        out.extend_from_slice(&chunk);
                    }
                    if overflow {
                        self.keep_alive = false;
                        self.out = Out::Done;
                        return Poll::Ready(Ok(()));
                    }
                }
                Poll::Ready(None) => {
                    match framing {
                        Framing::Chunked(_) => self.write_buffer().extend_from_slice(b"0\r\n\r\n"),
                        // The body was shorter than its Content-Length: the client can only
                        // tell by the connection closing
                        Framing::Length(left) if *left > 0 => self.keep_alive = false,
                        _ => {}
                    }
                    self.out = Out::Done;
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }

    // Moves the request body along: a chunk for the body when it asks for one, or the rest
    // thrown away once it's dropped. Ready(Ok(true)) when it handed the body something.
    fn poll_body_in(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, ()>> {
        let Some(in_body) = &mut self.in_body else {
            return Poll::Ready(Ok(false));
        };
        // The client asked whether to send the body, and got (the start of) the response instead
        // of a 100 Continue. It may never send the body now, and what it does send can be the
        // body or another request, with no telling which. So nothing more is read, and the
        // connection closes after the response.
        if !matches!(self.out, Out::WaitingHead) && in_body.is_on_hold() {
            let error = io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the response started before the client was asked for the body",
            );
            return Poll::Ready(Ok(self.end_body(Err(error), false, cx)));
        }
        let discarding = match in_body.channel.wants_chunk(cx.waker()) {
            None => true,
            Some(true) => false,
            Some(false) => return Poll::Ready(Ok(false)),
        };

        loop {
            let Some(in_body) = &mut self.in_body else {
                return Poll::Ready(Ok(false));
            };
            if in_body.decoder.is_done() {
                if !discarding {
                    in_body.channel.send(Ok(None), cx.waker());
                }
                return Poll::Ready(Ok(!discarding));
            }

            // What's already in the read buffer
            if self.read_at < self.read.len() {
                match in_body
                    .decoder
                    .decode(&self.read[self.read_at..], &mut in_body.trailers)
                {
                    Ok((used, data)) => {
                        let start = self.read_at;
                        self.read_at += used;
                        if let Some((from, to)) = data {
                            if discarding {
                                in_body.discarded += (to - from) as u64;
                                if in_body.discarded > MAX_DISCARDED_BODY {
                                    // Not worth reading: the connection closes instead
                                    self.keep_alive = false;
                                    self.in_body = None;
                                    return Poll::Ready(Ok(false));
                                }
                            } else {
                                let chunk = copy_out(&self.read[start + from..start + to]);
                                in_body
                                    .channel
                                    .send(Ok(Some(Frame::data(chunk))), cx.waker());
                                return Poll::Ready(Ok(true));
                            }
                        }
                        if in_body.decoder.is_done() && !discarding && !in_body.trailers.is_empty()
                        {
                            let trailers = std::mem::take(&mut in_body.trailers);
                            match parse_trailers(&trailers) {
                                Ok(headers) => {
                                    in_body
                                        .channel
                                        .send(Ok(Some(Frame::trailers(headers))), cx.waker());
                                    in_body.channel.close(Ok(()));
                                    return Poll::Ready(Ok(true));
                                }
                                Err(error) => {
                                    return Poll::Ready(Ok(self.end_body(
                                        Err(error),
                                        discarding,
                                        cx,
                                    )))
                                }
                            }
                        }
                        if self.read_at == self.read.len() {
                            self.read.clear();
                            self.read_at = 0;
                        }
                        continue;
                    }
                    Err(error) => {
                        // A broken body: the rest of the connection can't be made sense of
                        return Poll::Ready(Ok(self.end_body(Err(error), discarding, cx)));
                    }
                }
            }

            if self.read_closed {
                // The client stopped sending before the end of the body
                let error = io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the client stopped sending before the end of the body",
                );
                return Poll::Ready(Ok(self.end_body(Err(error), discarding, cx)));
            }

            // The client waits for a 100 Continue before it sends the body
            if in_body.is_on_hold() && !discarding {
                in_body.sent_continue = true;
                self.write_buffer()
                    .extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
            }
            if self.written < self.write.len() {
                if let Poll::Ready(Err(_)) = self.poll_flush(cx) {
                    return Poll::Ready(Err(()));
                }
            }

            match self.poll_read_more(cx) {
                Poll::Ready(Ok(0)) => self.read_closed = true,
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(error)) => {
                    self.read_closed = true;
                    return Poll::Ready(Ok(self.end_body(Err(error), discarding, cx)));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    // The body can't be read to its end: the handlers get the error (unless the body was
    // dropped), and the connection closes once the response is out. True when the body got it.
    fn end_body(&mut self, error: io::Result<()>, discarding: bool, cx: &Context<'_>) -> bool {
        self.keep_alive = false;
        let Some(in_body) = self.in_body.take() else {
            return false;
        };
        if discarding {
            return false;
        }
        if let Err(error) = error {
            in_body.channel.send(Err(error), cx.waker());
        }
        true
    }
}

fn parse_trailers(raw: &[u8]) -> io::Result<HeaderMap> {
    let mut fields = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let headers = match httparse::parse_headers(raw, &mut fields) {
        Ok(httparse::Status::Complete((_, headers))) => headers,
        _ => return Err(invalid("invalid trailers")),
    };
    let mut map = HeaderMap::new();
    for field in headers {
        let name = HeaderName::from_bytes(field.name.as_bytes())
            .map_err(|_| invalid("invalid trailer name"))?;
        let value =
            HeaderValue::from_bytes(field.value).map_err(|_| invalid("invalid trailer value"))?;
        map.append(name, value);
    }
    Ok(map)
}

fn has_token(value: &[u8], token: &[u8]) -> bool {
    value
        .split(|&byte| byte == b',')
        .any(|part| trim(part).eq_ignore_ascii_case(token))
}

// The names in the Trailer header of a response
fn announced_trailers(headers: &HeaderMap) -> Vec<HeaderName> {
    headers
        .get_all(header::TRAILER)
        .iter()
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
        .filter_map(|name| HeaderName::from_bytes(trim(name)).ok())
        .collect()
}

// The end of a chunked body, with the trailers that were announced. Like hyper, we leave out the
// ones that would change what the response means once it's already been handled.
fn write_trailers(out: &mut Vec<u8>, announced: &[HeaderName], trailers: &HeaderMap) {
    const NEVER: [HeaderName; 12] = [
        header::AUTHORIZATION,
        header::CACHE_CONTROL,
        header::CONTENT_ENCODING,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::CONTENT_TYPE,
        header::HOST,
        header::MAX_FORWARDS,
        header::SET_COOKIE,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
    ];
    out.extend_from_slice(b"0\r\n");
    for (name, value) in trailers {
        if announced.contains(name) && !NEVER.contains(name) {
            out.extend_from_slice(name.as_str().as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(value.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
    }
    out.extend_from_slice(b"\r\n");
}

fn write_status_line(out: &mut Vec<u8>, status: StatusCode) {
    let line: &[u8] = match status.as_u16() {
        200 => b"HTTP/1.1 200 OK\r\n",
        201 => b"HTTP/1.1 201 Created\r\n",
        204 => b"HTTP/1.1 204 No Content\r\n",
        301 => b"HTTP/1.1 301 Moved Permanently\r\n",
        302 => b"HTTP/1.1 302 Found\r\n",
        304 => b"HTTP/1.1 304 Not Modified\r\n",
        400 => b"HTTP/1.1 400 Bad Request\r\n",
        401 => b"HTTP/1.1 401 Unauthorized\r\n",
        403 => b"HTTP/1.1 403 Forbidden\r\n",
        404 => b"HTTP/1.1 404 Not Found\r\n",
        500 => b"HTTP/1.1 500 Internal Server Error\r\n",
        _ => {
            out.extend_from_slice(b"HTTP/1.1 ");
            out.extend_from_slice(status.as_str().as_bytes());
            out.push(b' ');
            out.extend_from_slice(status.canonical_reason().unwrap_or("").as_bytes());
            out.extend_from_slice(b"\r\n");
            return;
        }
    };
    out.extend_from_slice(line);
}

// A number in hexadecimal, for the size of a chunk
fn hex(mut value: usize, buffer: &mut [u8; 16]) -> &[u8] {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut at = buffer.len();
    loop {
        at -= 1;
        buffer[at] = DIGITS[value & 15];
        value >>= 4;
        if value == 0 {
            break;
        }
    }
    &buffer[at..]
}

// A connection handed over to hyper, which first reads again what we had already read
struct Replay<T> {
    replay: Bytes,
    io: T,
}

impl<T: Read + Unpin> Read for Replay<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.replay.is_empty() {
            let size = self.replay.len().min(buf.remaining());
            let replay = self.replay.split_to(size);
            buf.put_slice(&replay);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<T: Write + Unpin> Write for Replay<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}
