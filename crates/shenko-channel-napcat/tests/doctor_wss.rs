//! Independent-process regression: a `wss://` doctor probe must return a
//! structured report when the TLS handshake cannot complete, never panic.
//!
//! The bug this guards: with both `ring` and `aws-lc-rs` compiled in (the
//! whole-workspace feature set), rustls cannot pick a default crypto provider
//! and `connect_async` panics *after TCP connect, before the handshake* —
//! before any structured error or JSON report. This test runs in its own test
//! binary so no other test in the process can pre-install a provider and mask
//! the panic; the pre-fix code panics here even though the workspace passes.

use std::time::Duration;

use tokio::io::AsyncReadExt as _;
use shenko_channel_napcat::probe_napcat;

#[tokio::test]
async fn wss_doctor_reports_a_handshake_failure_instead_of_panicking() {
    assert!(
        rustls::crypto::CryptoProvider::get_default().is_none(),
        "the test process must start with no default provider, else the \
         pre-fix panic is masked by an earlier installer"
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // Accept the TCP connection and read exactly one TLS ClientHello, then
    // drop the socket: a server that never answers TLS, the worst case the
    // provider bug used to crash on. The client may abort the connection as
    // soon as the report is built, so a truncated read is tolerated after
    // the record header proved a TLS handshake started.
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        // Read the TLS record header (type, version, length) and the record
        // body to see it is a ClientHello. The length lives in bytes 3..=4;
        // bytes 1..=2 are the version. The client may abort right after the
        // record header once it observes the dead peer, so tolerate a
        // truncated body read.
        let mut header = [0u8; 5];
        stream.read_exact(&mut header).await.expect("read TLS record header");
        assert_eq!(&header[0..1], &[0x16], "TLS handshake record expected");
        let length = u16::from_be_bytes([header[3], header[4]]) as usize;
        let mut body = vec![0u8; length];
        match stream.read_exact(&mut body).await {
            Ok(_) => assert_eq!(body[0], 0x01, "ClientHello expected"),
            Err(error) => {
                assert!(
                    error.kind() == std::io::ErrorKind::UnexpectedEof,
                    "TLS record body read failed: {error}"
                );
            }
        }
    });

    let report = probe_napcat(&format!("wss://{addr}"), None, Some(42), Duration::from_secs(2)).await;
    server.await.unwrap();

    assert_eq!(report.status, "unknown", "report: {report:?}");
    assert_eq!(report.channel, "qq");
    assert_eq!(report.account, "qq:42");
    assert!(report.read_only);
    assert_eq!(report.endpoint, format!("wss://{addr}"));
    assert_eq!(report.observed_user_id, None);
    let detail = report.detail.as_ref().expect("a failed probe explains itself");
    assert!(
        detail.contains("websocket connect failed"),
        "expected the TLS failure to be reported as a connect failure: {detail}"
    );
    assert!(
        !detail.contains("Could not automatically determine"),
        "the provider panic text leaked into the report: {detail}"
    );
    // The report is the machine-readable output `channels doctor --napcat`
    // serializes; it must survive the failure.
    let json = serde_json::to_string(&report).expect("doctor report serializes");
    assert!(json.contains("\"status\":\"unknown\""), "json: {json}");
}