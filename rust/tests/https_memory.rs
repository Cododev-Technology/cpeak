// What a big response costs over HTTPS while its client takes its time: a few buffers, and not a
// second, encrypted copy of it. In a file of its own, since it looks at the memory of the whole
// process.
#![cfg(target_os = "linux")]
mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use cpeak::{Cpeak, CpeakOptions, HttpsOptions};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

const MB: usize = 1024 * 1024;

// The test certificate is one we made ourselves, so no client would trust it. This one does.
#[derive(Debug)]
struct TrustsAnything(Arc<CryptoProvider>);

impl ServerCertVerifier for TrustsAnything {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn connect(port: u16) -> StreamOwned<ClientConnection, TcpStream> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(TrustsAnything(provider)))
        .with_no_client_auth();
    let client =
        ClientConnection::new(Arc::new(config), ServerName::try_from("localhost").unwrap())
            .unwrap();
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    StreamOwned::new(client, stream)
}

// The memory this process uses, in bytes
fn memory() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status
        .lines()
        .find(|line| line.starts_with("VmRSS:"))
        .unwrap();
    let kilobytes: usize = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kilobytes * 1024
}

// The memory once it stops changing. The server's worker threads (one per core) are still starting
// when the port is known, and on a machine with many cores what they take adds up to more than
// what we look for.
fn settled_memory() -> usize {
    let mut last = memory();
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(200));
        let now = memory();
        if now.abs_diff(last) < MB / 4 {
            return now;
        }
        last = now;
    }
    last
}

// Made once and shared by the responses, so what grows is what the connection adds
fn body() -> bytes::Bytes {
    static BODY: OnceLock<bytes::Bytes> = OnceLock::new();
    BODY.get_or_init(|| vec![b'x'; 50 * MB].into()).clone()
}

#[test]
fn should_not_keep_an_encrypted_copy_of_a_big_response() {
    body();
    let port = common::serve(|| {
        let mut app = Cpeak::new(CpeakOptions {
            https: Some(HttpsOptions {
                key: include_str!("files/key.pem").to_string(),
                cert: include_str!("files/cert.pem").to_string(),
            }),
            ..Default::default()
        });
        app.route("get", "/big", async |_req, res| res.end(body()));
        app
    });

    let before = settled_memory();
    let mut connection = connect(port);
    connection
        .write_all(b"GET /big HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    // The client takes the start of it, and then nothing for a while
    connection.read_exact(&mut [0; 64]).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let added = memory().saturating_sub(before);
    assert!(added < 20 * MB, "{} MB for a 50 MB response", added / MB);
}
