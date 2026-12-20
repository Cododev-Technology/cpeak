// How a connection speaks HTTP/1.1, checked with raw bytes over a socket.
//
// The ways it could go wrong, and the test for each:
// - pipelined requests (sent without waiting) get all their responses, in order: pipelining
// - a response goes out while the next pipelined request is still running: pipelining_a_slow_one
// - a handler that keeps going after res.end() holds back neither its response nor the next
//   request: handler_that_keeps_going
// - a handler that reads the body after its response gets all of it, and its end:
//   body_after_the_response
// - a body that comes in pieces, after the head, is read whole: body_in_pieces
// - a chunked body (with an extension and trailers, even one byte at a time) is read whole:
//   chunked_body, chunked_body_byte_by_byte
// - chunked bodies that come in whole with their heads, one after the other (empty, of one
//   chunk, of more), each get theirs and leave the next request as it is: chunked_bodies_in_one_go
// - a broken chunked body that came in whole is still refused: broken_chunked_body
// - a request whose body length can't be told for sure is refused: unclear_length
// - a chunked body with broken trailers is refused, and what comes after it isn't taken for more
//   of them: broken_trailers
// - a head that's too big is refused with a 431: too_big_head
// - a broken request line is refused with a 400: broken_request_line
// - a URL that http::Uri doesn't take is refused with a 400, and the ones it takes aren't:
//   broken_url, unusual_urls
// - what comes after a # in the URL is dropped: url_with_a_fragment
// - Connection: close and HTTP/1.0 close the connection after the response, and HTTP/1.0 with
//   keep-alive keeps it: closing_and_keeping
// - a HEAD gets the length of the body, without the body: head_request
// - 204 and 304 go out without a body: no_body_statuses
// - Expect: 100-continue gets a 100 Continue before the body is sent: expect_continue
// - a client that waits for a 100 Continue and gets its response instead isn't told to continue
//   after it, and the connection closes, so its next request isn't taken for the body:
//   expect_continue_with_an_unread_body
// - the same when the response has only started, and the handler then reads the body: it gets an
//   error, instead of waiting for a client that waits for it:
//   expect_continue_after_the_response_started
// - a body the handler doesn't read doesn't get in the way of the next request:
//   unread_body_then_next_request
// - a body too big to throw away closes the connection after the response: huge_unread_body
// - a handler that reads the body after its client left gets an error, and isn't left waiting:
//   body_of_a_client_that_left
// - a streamed response goes out in valid chunks: streamed_response
// - the trailers of a response go out when the client takes trailers and the response announced
//   them, and only then: response_trailers
// - the responses carry a Date header: date_header
// - the framing headers a handler sets itself (a Content-Length for a streamed body, a wrong
//   one, a Transfer-Encoding, one for a HEAD) go out as HTTP/1.1 wants, once: framing_headers
// - the query and the route parameters of a request (whose maps the worker reuses) don't carry
//   over to the next one: query_and_params_one_after_the_other
// - a big body (sent as it is, not copied into the write buffer) comes out whole and in order,
//   streamed or not, and the next response comes after it: big_bodies
// - a request split in two at any byte (between a CR and its LF, in the middle of a length or
//   of a chunk size) is read like a whole one: every_split_point
mod common;

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::serve;
use cpeak::{cpeak, Cpeak};
use http_body_util::BodyExt;

// A handler got an error instead of the body, when its client was gone
static STOPPED_READING: AtomicBool = AtomicBool::new(false);

// A handler read all of a body after its response, and found its end
static READ_LATER: AtomicBool = AtomicBool::new(false);

// Waits until `flag` is set, for 5 seconds at most
fn is_set(flag: &AtomicBool) -> bool {
    let start = Instant::now();
    while !flag.load(Ordering::SeqCst) {
        if start.elapsed() > Duration::from_secs(5) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

// How long the slow handlers take. What shouldn't wait for them has to take less than half.
const SLOW: Duration = Duration::from_secs(2);

fn app() -> Cpeak {
    let mut server = cpeak();

    server.route("get", "/hello", async |_req, res| {
        res.set_header("Content-Type", "text/plain").end("hello")
    });
    server.route("head", "/hello", async |_req, res| {
        res.set_header("Content-Type", "text/plain").end("hello")
    });

    // Keeps going for a while after its response, and takes a while before it
    server.route("get", "/keeps-going", async |_req, res| {
        res.end("sent")?;
        tokio::time::sleep(SLOW).await;
        Ok(())
    });
    server.route("get", "/slow", async |_req, res| {
        tokio::time::sleep(SLOW).await;
        res.end("slow")
    });
    server.route("post", "/read-later", async |req, res| {
        res.end("sent")?;
        let mut body = Vec::new();
        while let Some(chunk) = req.chunk().await? {
            body.extend_from_slice(&chunk);
        }
        READ_LATER.store(body == b"helloworld", Ordering::SeqCst);
        Ok(())
    });

    // The body, back as it came
    server.route("post", "/echo", async |req, res| {
        let mut body = Vec::new();
        while let Some(chunk) = req.chunk().await? {
            body.extend_from_slice(&chunk);
        }
        res.end(body)
    });

    server.route("post", "/request-trailers", async |req, res| {
        let body = req.as_http_mut().body_mut().collect().await.unwrap();
        let checksum = body.trailers().unwrap()["x-checksum"].to_str().unwrap();
        res.end(checksum.to_owned())
    });
    server.route("get", "/exact-body", async |_req, res| {
        let response = cpeak::http::Response::builder()
            .header("transfer-encoding", "chunked")
            .body(http_body_util::Full::new(bytes::Bytes::from_static(
                b"hello",
            )))
            .unwrap();
        res.send_response(response)
    });

    // Starts its response, and asks for the body a while later
    server.route("post", "/respond-then-read", async |req, res| {
        let _ = res.write("one").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = res.write("two").await;
        STOPPED_READING.store(req.chunk().await.is_err(), Ordering::SeqCst);
        Ok(())
    });

    // Reads the body once its response has started
    server.route("post", "/start-then-read", async |req, res| {
        res.write("started,").await?;
        res.end(match req.chunk().await {
            Ok(_) => "read",
            Err(_) => "refused",
        })
    });

    // Doesn't read the body
    server.route("post", "/ignore", async |_req, res| res.end("ignored"));
    server.route("post", "/ignore-keep-alive", async |_req, res| {
        res.set_header("Connection", "keep-alive").end("ignored")
    });

    // The sum of the query's a and b, and of the number in the body
    server.route("get", "/sum", sum);
    server.route("post", "/sum", sum);

    // 200KB at once, and 3 chunks of 40KB
    server.route("get", "/big", async |_req, res| {
        res.end(big_body(200 * 1024))
    });
    server.route("get", "/big-stream", async |_req, res| {
        let body = big_body(120 * 1024);
        res.write(body[..40 * 1024].to_vec()).await?;
        res.write(body[40 * 1024..80 * 1024].to_vec()).await?;
        res.end(body[80 * 1024..].to_vec())
    });

    server.route("get", "/empty", async |_req, res| res.status(204).end(""));

    server.route("get", "/echo-query/:name", async |req, res| {
        res.json(cpeak::json!({ "params": req.params, "query": req.query }))
    });

    // Framing headers set by the handler
    server.route("get", "/own-length", async |_req, res| {
        res.set_header("Content-Length", 5);
        res.write("hel").await?;
        res.end("lo")
    });
    server.route("get", "/wrong-length", async |_req, res| {
        res.set_header("Content-Length", 999).end("hello")
    });
    server.route("get", "/own-encoding", async |_req, res| {
        res.set_header("Transfer-Encoding", "chunked").end("hello")
    });
    server.route("head", "/own-length", async |_req, res| {
        res.set_header("Content-Length", 100).end("")
    });
    server.route("get", "/empty-with-length", async |_req, res| {
        res.set_header("Content-Length", 5).status(204).end("")
    });
    server.route("get", "/same", async |_req, res| res.status(304).end(""));

    server.route("get", "/stream", async |_req, res| {
        res.set_header("Content-Type", "text/plain");
        res.write("one,").await?;
        res.write("two,").await?;
        res.end("three")
    });

    // A body with trailers: two announced ones (one of them can't be a trailer), and one that isn't
    server.route("get", "/trailers", async |_req, res| {
        let mut trailers = cpeak::http::HeaderMap::new();
        trailers.insert("x-checksum", "abc".parse().unwrap());
        trailers.insert("content-type", "text/plain".parse().unwrap());
        trailers.insert("x-surprise", "boo".parse().unwrap());
        let body = http_body_util::Full::new(bytes::Bytes::from("hello"))
            .with_trailers(async move { Some(Ok(trailers)) });
        let response = cpeak::http::Response::builder()
            .header("trailer", "X-Checksum, Content-Type")
            .body(body)
            .unwrap();
        res.send_response(response)
    });

    server
}

async fn sum(
    req: &mut cpeak::CpeakRequest,
    res: &mut cpeak::CpeakResponse,
) -> Result<(), cpeak::CpeakError> {
    let mut body = Vec::new();
    while let Some(chunk) = req.chunk().await? {
        body.extend_from_slice(&chunk);
    }
    let number = |text: &str| text.trim().parse::<i64>().unwrap_or(0);
    let sum =
        number(&req.query["a"]) + number(&req.query["b"]) + number(&String::from_utf8_lossy(&body));
    res.end(sum.to_string())
}

// Bytes that differ along the way, so a piece out of place shows
fn big_body(size: usize) -> Vec<u8> {
    (0..size).map(|at| b'a' + (at % 26) as u8).collect()
}

fn connect() -> TcpStream {
    let port = serve(app);
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
}

// Everything the server sends until it closes the connection
fn read_all(stream: &mut TcpStream) -> String {
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    String::from_utf8_lossy(&raw).into_owned()
}

// The same, for a connection that has to close: staying open is an error, not just the end of
// what there was to read
fn read_until_closed(stream: &mut TcpStream) -> String {
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .expect("the connection didn't close");
    String::from_utf8_lossy(&raw).into_owned()
}

// One response off a connection that stays open: its head, and a body of Content-Length bytes
fn read_response(stream: &mut TcpStream) -> (String, String) {
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        let read = stream.read(&mut byte).unwrap();
        assert_eq!(
            read, 1,
            "the connection closed in the middle of a head: {raw:?}"
        );
        raw.push(byte[0]);
    }
    let head = String::from_utf8(raw).unwrap();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).unwrap();
    (head, String::from_utf8(body).unwrap())
}

fn status_of(head: &str) -> &str {
    head.lines().next().unwrap_or("")
}

#[test]
fn pipelining() {
    let mut stream = connect();
    let mut requests = Vec::new();
    for _ in 0..16 {
        requests.extend_from_slice(b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\n");
    }
    requests.extend_from_slice(b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n\r\nlast");
    stream.write_all(&requests).unwrap();
    for _ in 0..16 {
        let (head, body) = read_response(&mut stream);
        assert_eq!(status_of(&head), "HTTP/1.1 200 OK");
        assert_eq!(body, "hello");
    }
    assert_eq!(read_response(&mut stream).1, "last");
}

#[test]
fn pipelining_a_slow_one() {
    let mut stream = connect();
    let start = Instant::now();
    stream
        .write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\nGET /slow HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    assert_eq!(read_response(&mut stream).1, "hello");
    assert!(start.elapsed() < SLOW / 2, "{:?}", start.elapsed());
    assert_eq!(read_response(&mut stream).1, "slow");
}

#[test]
fn handler_that_keeps_going() {
    let mut stream = connect();
    let start = Instant::now();
    for _ in 0..2 {
        stream
            .write_all(b"GET /keeps-going HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        assert_eq!(read_response(&mut stream).1, "sent");
    }
    assert!(start.elapsed() < SLOW / 2, "{:?}", start.elapsed());
}

#[test]
fn body_after_the_response() {
    let mut stream = connect();
    stream
        .write_all(b"POST /read-later HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\nhello")
        .unwrap();
    assert_eq!(read_response(&mut stream).1, "sent");
    // The handler is waiting for the rest by now
    std::thread::sleep(Duration::from_millis(50));
    stream.write_all(b"world").unwrap();
    assert!(is_set(&READ_LATER), "the handler is still waiting");
}

#[test]
fn body_in_pieces() {
    let mut stream = connect();
    stream
        .write_all(b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 11\r\n\r\nhel")
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));
    stream.write_all(b"lo wo").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    stream.write_all(b"rld").unwrap();
    assert_eq!(read_response(&mut stream).1, "hello world");

    // The connection is still good for the next one
    stream
        .write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    assert_eq!(read_response(&mut stream).1, "hello");
}

const CHUNKED: &[u8] = b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;name=value\r\n world\r\n0\r\nTrailer: x\r\n\r\n";

#[test]
fn chunked_body() {
    let mut stream = connect();
    stream.write_all(CHUNKED).unwrap();
    assert_eq!(read_response(&mut stream).1, "hello world");
    stream.write_all(CHUNKED).unwrap();
    assert_eq!(read_response(&mut stream).1, "hello world");
}

#[test]
fn chunked_body_byte_by_byte() {
    let mut stream = connect();
    stream.set_nodelay(true).unwrap();
    for byte in CHUNKED {
        stream.write_all(&[*byte]).unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(read_response(&mut stream).1, "hello world");
}

#[test]
fn chunked_bodies_in_one_go() {
    let mut stream = connect();
    let mut requests = CHUNKED.to_vec();
    requests.extend_from_slice(
        b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    );
    requests.extend_from_slice(
        b"POST /sum?a=1&b=2 HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n20\r\n0\r\n\r\n",
    );
    requests.extend_from_slice(b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\n");
    stream.write_all(&requests).unwrap();
    assert_eq!(read_response(&mut stream).1, "hello world");
    assert_eq!(read_response(&mut stream).1, "");
    assert_eq!(read_response(&mut stream).1, "23");
    assert_eq!(read_response(&mut stream).1, "hello");
}

#[test]
fn broken_chunked_body() {
    for request in [
        &b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nhello\r\n0\r\n\r\n"[..],
        b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n",
    ] {
        let mut stream = connect();
        stream.write_all(request).unwrap();
        let response = read_all(&mut stream);
        assert!(!response.contains("200 OK"), "{response}");
    }
}

#[test]
fn unclear_length() {
    for request in [
        &b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\nhello"[..],
        b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: gzip\r\n\r\nhello",
        b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello",
        b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: -5\r\n\r\nhello",
    ] {
        let mut stream = connect();
        stream.write_all(request).unwrap();
        let response = read_all(&mut stream);
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request"),
            "{response}"
        );
    }
}

#[test]
fn broken_trailers() {
    for end in [
        // Lines that end without their CR
        &b"0\r\n\n"[..],
        b"0\r\nX-One: 1\n\n",
        b"0\r\nX-One: 1\n\r\n",
        // Lines that aren't a header
        b"0\r\n!!!\r\n\r\n",
        b"0\r\n: 1\r\n\r\n",
        b"0\r\nX One: 1\r\n\r\n",
        b"0\r\n X-One: 1\r\n\r\n",
        // A CR or a control character in a value
        b"0\r\nX-One: 1\r2\r\n\r\n",
        b"0\r\nX-One: \x00\r\n\r\n",
    ] {
        for path in ["/echo", "/ignore"] {
            let mut request = format!(
                "POST {path} HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n"
            )
            .into_bytes();
            request.extend_from_slice(end);
            // Read as trailers, this one would disappear, and the one after it get its response
            request.extend_from_slice(b"GET /sum?a=1&b=2 HTTP/1.1\r\nHost: x\r\n\r\n");
            request.extend_from_slice(b"GET /sum?a=3&b=4 HTTP/1.1\r\nHost: x\r\n\r\n");

            let mut stream = connect();
            stream.write_all(&request).unwrap();
            let response = read_all(&mut stream);
            let end = end.escape_ascii();
            // The connection closes (read_all came back) after the response to the first one
            assert_eq!(
                response.matches("HTTP/1.1 ").count(),
                1,
                "{end}: {response}"
            );
            let status = if path == "/echo" {
                "HTTP/1.1 400 Bad Request"
            } else {
                "HTTP/1.1 200 OK"
            };
            assert_eq!(status_of(&response), status, "{end}");
        }
    }
}

#[test]
fn too_big_head() {
    let mut stream = connect();
    let mut request = b"GET /hello HTTP/1.1\r\nHost: x\r\nX-Big: ".to_vec();
    request.extend(std::iter::repeat_n(b'a', 128 * 1024));
    request.extend_from_slice(b"\r\n\r\n");
    let _ = stream.write_all(&request);
    let response = read_all(&mut stream);
    assert!(response.starts_with("HTTP/1.1 431"), "{response}");
}

#[test]
fn broken_request_line() {
    let mut stream = connect();
    stream.write_all(b"GET /hello HTTP/9\r\n\r\n").unwrap();
    let response = read_all(&mut stream);
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
}

#[test]
fn broken_url() {
    for url in ["/hello?\"", "/hello?<", "/hello?a=1>", "/hel<lo", "/hel`lo"] {
        let mut stream = connect();
        stream
            .write_all(format!("GET {url} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .unwrap();
        let response = read_all(&mut stream);
        assert!(response.starts_with("HTTP/1.1 400"), "{url}: {response}");
    }
}

#[test]
fn unusual_urls() {
    let mut stream = connect();
    for url in [
        "/hello?",
        "/hello?a=1&b=%20+c;d,e:f@g!h$i'(j)*k~l/m?n",
        "/hello?{a}|b\\c^d`[e]",
        "/hello?\u{e9}",
    ] {
        stream
            .write_all(format!("GET {url} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .unwrap();
        let (head, body) = read_response(&mut stream);
        assert_eq!(status_of(&head), "HTTP/1.1 200 OK", "{url}");
        assert_eq!(body, "hello", "{url}");
    }
}

#[test]
fn url_with_a_fragment() {
    let mut stream = connect();
    for (url, text) in [
        ("/sum?a=1&b=2#&b=3", "3"),
        ("/sum?a=1&b=2#", "3"),
        ("/hello#?a=1", "hello"),
    ] {
        stream
            .write_all(format!("GET {url} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .unwrap();
        let (head, body) = read_response(&mut stream);
        assert_eq!(status_of(&head), "HTTP/1.1 200 OK", "{url}");
        assert_eq!(body, text, "{url}");
    }
}

#[test]
fn closing_and_keeping() {
    let mut stream = connect();
    stream
        .write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let response = read_all(&mut stream);
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(response.to_lowercase().contains("connection: close"));
    assert!(response.ends_with("hello"));

    let mut stream = connect();
    stream.write_all(b"GET /hello HTTP/1.0\r\n\r\n").unwrap();
    assert!(read_all(&mut stream).ends_with("hello"));

    let mut stream = connect();
    stream
        .write_all(b"GET /hello HTTP/1.0\r\nConnection: keep-alive\r\n\r\n")
        .unwrap();
    let (head, body) = read_response(&mut stream);
    assert!(
        head.to_lowercase().contains("connection: keep-alive"),
        "{head}"
    );
    assert_eq!(body, "hello");
    stream
        .write_all(b"GET /hello HTTP/1.0\r\nConnection: keep-alive\r\n\r\n")
        .unwrap();
    assert_eq!(read_response(&mut stream).1, "hello");
}

#[test]
fn head_request() {
    let mut stream = connect();
    stream
        .write_all(b"HEAD /hello HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        raw.push(byte[0]);
    }
    let head = String::from_utf8(raw).unwrap().to_lowercase();
    assert!(head.contains("content-length: 5"), "{head}");

    // No body: what comes next is the response to the next request
    stream
        .write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let (head, body) = read_response(&mut stream);
    assert_eq!(status_of(&head), "HTTP/1.1 200 OK");
    assert_eq!(body, "hello");
}

#[test]
fn no_body_statuses() {
    let mut stream = connect();
    stream
        .write_all(b"GET /empty HTTP/1.1\r\nHost: x\r\n\r\nGET /same HTTP/1.1\r\nHost: x\r\n\r\nGET /hello HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let (head, body) = read_response(&mut stream);
    assert_eq!(status_of(&head), "HTTP/1.1 204 No Content");
    assert!(!head.to_lowercase().contains("content-length"), "{head}");
    assert_eq!(body, "");
    let (head, body) = read_response(&mut stream);
    assert_eq!(status_of(&head), "HTTP/1.1 304 Not Modified");
    assert_eq!(body, "");
    assert_eq!(read_response(&mut stream).1, "hello");
}

// The values of a header in a response head, lowercased
fn values_of(head: &str, name: &str) -> Vec<String> {
    head.lines()
        .filter_map(|line| {
            let (header, value) = line.split_once(':')?;
            header
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_lowercase())
        })
        .collect()
}

#[test]
fn framing_headers() {
    let mut stream = connect();
    for (path, length, body) in [
        ("/own-length", "5", "hello"),
        ("/wrong-length", "5", "hello"),
        ("/own-encoding", "5", "hello"),
    ] {
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .unwrap();
        let (head, got) = read_response(&mut stream);
        assert_eq!(
            values_of(&head, "content-length"),
            [length],
            "{path}: {head}"
        );
        assert!(
            values_of(&head, "transfer-encoding").is_empty(),
            "{path}: {head}"
        );
        assert_eq!(got, body, "{path}");
    }

    // A HEAD keeps the length its handler gave, and has no body
    stream
        .write_all(b"HEAD /own-length HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        raw.push(byte[0]);
    }
    let head = String::from_utf8(raw).unwrap();
    assert_eq!(values_of(&head, "content-length"), ["100"], "{head}");

    // A 204 has no length, whatever the handler set
    stream
        .write_all(b"GET /empty-with-length HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let (head, body) = read_response(&mut stream);
    assert_eq!(status_of(&head), "HTTP/1.1 204 No Content");
    assert!(values_of(&head, "content-length").is_empty(), "{head}");
    assert_eq!(body, "");

    // And the connection is still good
    stream
        .write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    assert_eq!(read_response(&mut stream).1, "hello");
}

#[test]
fn query_and_params_one_after_the_other() {
    let mut stream = connect();
    for (path, expected) in [
        (
            "/echo-query/first?a=1&b=two+words&dup=x&dup=y",
            serde_json::json!({ "params": { "name": "first" }, "query": { "a": "1", "b": "two words", "dup": "y" } }),
        ),
        (
            "/echo-query/se%20cond?c=%33",
            serde_json::json!({ "params": { "name": "se cond" }, "query": { "c": "3" } }),
        ),
        (
            "/echo-query/third",
            serde_json::json!({ "params": { "name": "third" }, "query": {} }),
        ),
        (
            "/echo-query/bad%ZZ?d",
            serde_json::json!({ "params": { "name": "bad%ZZ" }, "query": { "d": "" } }),
        ),
    ] {
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .unwrap();
        let (_, body) = read_response(&mut stream);
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got, expected, "{path}");
    }
}

#[test]
fn expect_continue() {
    let mut stream = connect();
    stream
        .write_all(
            b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n",
        )
        .unwrap();
    let mut continue_line = [0u8; 25];
    stream.read_exact(&mut continue_line).unwrap();
    assert_eq!(&continue_line, b"HTTP/1.1 100 Continue\r\n\r\n");
    stream.write_all(b"hello").unwrap();
    assert_eq!(read_response(&mut stream).1, "hello");
}

#[test]
fn expect_continue_with_an_unread_body() {
    let mut stream = connect();
    stream
        .write_all(
            b"POST /ignore HTTP/1.1\r\nHost: x\r\nContent-Length: 60\r\n\
              Expect: 100-continue\r\n\r\n",
        )
        .unwrap();
    let response = read_until_closed(&mut stream);
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    assert!(response.contains("\r\nconnection: close\r\n"), "{response}");
    assert!(response.ends_with("\r\n\r\nignored"), "{response}");
}

#[test]
fn expect_continue_after_the_response_started() {
    let mut stream = connect();
    stream
        .write_all(
            b"POST /start-then-read HTTP/1.1\r\nHost: x\r\nContent-Length: 60\r\n\
              Expect: 100-continue\r\n\r\n",
        )
        .unwrap();
    let response = read_until_closed(&mut stream);
    assert!(response.contains("\r\nconnection: close\r\n"), "{response}");
    assert!(
        response.ends_with("\r\n\r\n8\r\nstarted,\r\n7\r\nrefused\r\n0\r\n\r\n"),
        "{response}"
    );
}

#[test]
fn unread_body_then_next_request() {
    let mut stream = connect();
    stream
        .write_all(b"POST /ignore HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\n01234")
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));
    stream
        .write_all(b"56789GET /hello HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    assert_eq!(read_response(&mut stream).1, "ignored");
    assert_eq!(read_response(&mut stream).1, "hello");
}

#[test]
fn huge_unread_body() {
    let mut stream = connect();
    stream
        .write_all(b"POST /ignore HTTP/1.1\r\nHost: x\r\nContent-Length: 100000000\r\n\r\nabc")
        .unwrap();
    let (head, body) = read_response(&mut stream);
    assert_eq!(body, "ignored");
    assert!(head.to_lowercase().contains("connection: close"), "{head}");
    let _ = stream.shutdown(Shutdown::Write);
}

#[test]
fn body_of_a_client_that_left() {
    let mut stream = connect();
    stream
        .write_all(b"POST /respond-then-read HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\n")
        .unwrap();
    // Leaves with the start of the response unread, which resets the connection: the server finds
    // out when it writes the rest
    std::thread::sleep(Duration::from_millis(100));
    drop(stream);
    assert!(is_set(&STOPPED_READING), "the handler is still waiting");
}

#[test]
fn streamed_response() {
    let mut stream = connect();
    stream
        .write_all(b"GET /stream HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let response = read_all(&mut stream);
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(
        head.to_lowercase().contains("transfer-encoding: chunked"),
        "{head}"
    );
    assert_eq!(body, "4\r\none,\r\n4\r\ntwo,\r\n5\r\nthree\r\n0\r\n\r\n");
}

#[test]
fn response_trailers() {
    for (te, end) in [
        (
            "TE: trailers\r\n",
            "5\r\nhello\r\n0\r\nx-checksum: abc\r\n\r\n",
        ),
        (
            "TE: gzip, Trailers\r\n",
            "5\r\nhello\r\n0\r\nx-checksum: abc\r\n\r\n",
        ),
        ("", "5\r\nhello\r\n0\r\n\r\n"),
    ] {
        let mut stream = connect();
        stream
            .write_all(
                format!("GET /trailers HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{te}\r\n")
                    .as_bytes(),
            )
            .unwrap();
        let response = read_all(&mut stream);
        let (_, body) = response.split_once("\r\n\r\n").unwrap();
        assert_eq!(body, end, "{te}");
    }
}

#[test]
fn date_header() {
    let mut stream = connect();
    stream
        .write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let (head, _) = read_response(&mut stream);
    let date = head
        .lines()
        .find_map(|line| line.strip_prefix("date: "))
        .expect("a Date header");
    assert!(date.ends_with(" GMT") && date.len() == 29, "{date}");
}

#[test]
fn every_split_point() {
    let port = serve(app);
    let shapes: [(&str, &str); 5] = [
        ("GET /sum?a=13&b=42 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n", "55"),
        ("GET /sum?a=13&b=42 HTTP/1.1\r\nhost: x\r\nuser-agent: split/1.0\r\naccept: text/plain\r\nconnection: close\r\n\r\n", "55"),
        ("POST /sum?a=13&b=42 HTTP/1.1\r\nHost: x\r\ncontent-length: 2\r\nConnection: close\r\n\r\n20", "75"),
        ("POST /sum?a=13&b=42 HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\n20\r\n0\r\n\r\n", "75"),
        ("POST /sum?a=13&b=42 HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n1\r\n2\r\n1\r\n0\r\n0\r\n\r\n", "75"),
    ];
    let mut splits = Vec::new();
    for (request, expected) in shapes {
        for at in 1..request.len() {
            splits.push((request.as_bytes(), at, expected));
        }
    }
    // A batch at a time: each batch sends its first parts, waits once, and then the rest
    for batch in splits.chunks(128) {
        let mut streams: Vec<_> = batch
            .iter()
            .map(|(request, at, _)| {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
                stream.set_nodelay(true).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                stream.write_all(&request[..*at]).unwrap();
                stream
            })
            .collect();
        std::thread::sleep(Duration::from_millis(30));
        for (stream, (request, at, expected)) in streams.iter_mut().zip(batch) {
            stream.write_all(&request[*at..]).unwrap();
            let response = read_all(stream);
            assert!(
                response.starts_with("HTTP/1.1 200 OK")
                    && response.ends_with(&format!("\r\n\r\n{expected}")),
                "split at {at} of {:?}: {response}",
                String::from_utf8_lossy(request)
            );
        }
    }
}

#[test]
fn big_bodies() {
    let mut stream = connect();
    stream
        .write_all(b"GET /big HTTP/1.1\r\nHost: x\r\n\r\nGET /hello HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let (_, body) = read_response(&mut stream);
    assert_eq!(body.as_bytes(), big_body(200 * 1024));
    assert_eq!(read_response(&mut stream).1, "hello");

    let mut stream = connect();
    stream
        .write_all(b"GET /big-stream HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let response = read_all(&mut stream);
    let (_, chunked) = response.split_once("\r\n\r\n").unwrap();
    // Take the chunks apart
    let mut body = Vec::new();
    let mut rest = chunked.as_bytes();
    loop {
        let line_end = rest.windows(2).position(|pair| pair == b"\r\n").unwrap();
        let size =
            usize::from_str_radix(std::str::from_utf8(&rest[..line_end]).unwrap(), 16).unwrap();
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        body.extend_from_slice(&rest[..size]);
        assert_eq!(&rest[size..size + 2], b"\r\n");
        rest = &rest[size + 2..];
    }
    assert_eq!(body, big_body(120 * 1024));
}

#[test]
fn request_trailers_are_delivered() {
    let mut stream = connect();
    stream.write_all(b"POST /request-trailers HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\nX-Checksum: xyz\r\n\r\nGET /hello HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    assert_eq!(read_response(&mut stream).1, "xyz");
    assert_eq!(read_response(&mut stream).1, "hello");
}

#[test]
fn conflicting_body_framing() {
    let mut stream = connect();
    stream
        .write_all(b"GET /exact-body HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let raw = read_all(&mut stream);
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    assert!(!head.to_ascii_lowercase().contains("content-length:"));
    assert!(head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked"));
    assert_eq!(body, "5\r\nhello\r\n0\r\n\r\n");
}

#[test]
fn expect_continue_overrides_keep_alive() {
    let mut stream = connect();
    stream.write_all(b"POST /ignore-keep-alive HTTP/1.1\r\nHost: x\r\nContent-Length: 60\r\nExpect: 100-continue\r\n\r\n").unwrap();
    let response = read_until_closed(&mut stream).to_ascii_lowercase();
    assert!(response.contains("\r\nconnection: close\r\n"), "{response}");
    assert!(!response.contains("connection: keep-alive"), "{response}");
}
