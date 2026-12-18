// gzip at each level gives back a body that decodes to what was sent. With the `isal` feature,
// levels 1 and 2 are compressed by ISA-L instead of libdeflate, so run this both ways:
//   cargo test --test compression_levels
//   cargo test --test compression_levels --features isal
//
// The ways it could go wrong, and how each is checked:
// - the output isn't valid gzip, or loses or changes bytes: every case decodes it with flate2
//   and compares it with the body sent
// - a body that doesn't compress (random bytes) doesn't fit the room made for it: "random"
// - sizes around the edges (just over the threshold, a few KB, up to the 64KB that a body in
//   memory is compressed in one go below): every size in SIZES
// - the levels ISA-L doesn't do are compressed like before: every level in LEVELS
// - the Content-Length is the compressed size: checked on every response
mod common;

use std::io::Read;

use common::request;
use cpeak::{CompressionOptions, Cpeak, CpeakOptions, ZlibOptions};

const LEVELS: [u32; 5] = [0, 1, 2, 6, 9];
const SIZES: [usize; 6] = [1100, 4096, 9000, 20_000, 40_000, 65_000];

// JSON-like text that compresses, and bytes that don't
fn body(kind: &str, size: usize) -> Vec<u8> {
    match kind {
        "text" => {
            let item = r#"{"id":17,"name":"Alpha Widget","tags":["fast","new"],"total":14760},"#;
            item.bytes().cycle().take(size).collect()
        }
        _ => {
            let mut seed = size as u64 | 1;
            (0..size)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect()
        }
    }
}

fn app(level: u32) -> Cpeak {
    let mut server = Cpeak::new(CpeakOptions {
        compression: Some(CompressionOptions {
            gzip: ZlibOptions { level: Some(level) },
            ..Default::default()
        }),
        ..Default::default()
    });
    server.route("get", "/:kind/:size", async |req, res| {
        let data = body(&req.params["kind"], req.params["size"].parse().unwrap());
        res.compress("application/json", data, None).await
    });
    server
}

fn port(level: u32) -> u16 {
    match level {
        0 => common::serve(|| app(0)),
        1 => common::serve(|| app(1)),
        2 => common::serve(|| app(2)),
        6 => common::serve(|| app(6)),
        _ => common::serve(|| app(9)),
    }
}

#[test]
fn should_decode_to_the_same_body_at_every_level_and_size() {
    for level in LEVELS {
        for kind in ["text", "random"] {
            for size in SIZES {
                let response = request(port(level), "GET", &format!("/{kind}/{size}"))
                    .header("Accept-Encoding", "gzip")
                    .send();
                let case = format!("level {level}, {kind}, {size} bytes");
                assert_eq!(response.status, 200, "{case}");
                assert_eq!(response.header("content-encoding"), Some("gzip"), "{case}");
                assert_eq!(
                    response.header("content-length"),
                    Some(response.body.len().to_string().as_str()),
                    "{case}"
                );
                let mut decoded = Vec::new();
                flate2::read::GzDecoder::new(&response.body[..])
                    .read_to_end(&mut decoded)
                    .unwrap_or_else(|error| panic!("{case}: not valid gzip ({error})"));
                assert_eq!(decoded, body(kind, size), "{case}");
            }
        }
    }
}
