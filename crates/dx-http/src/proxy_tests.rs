use std::process::Command;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;

use crate::ProxyPolicy;
use crate::client::{ClientPolicy, build_client_with_proxy};
use crate::test_support::{FakeServer, Reply};

#[test]
fn proxy_parser() {
    for value in [
        "env",
        "direct",
        "http://proxy.test/",
        "https://proxy.test:443",
        "http://[::1]:8080",
        "socks4://proxy.test",
        "socks4a://proxy.test",
        "socks5://proxy.test",
        "socks5h://proxy.test",
    ] {
        ProxyPolicy::parse(value).unwrap_or_else(|error| panic!("{value}: {error}"));
    }

    for value in [
        "",
        "proxy.test:8080",
        "ftp://proxy.test",
        "http:///proxy.test",
        "http://proxy.test:",
        "http://proxy.test:65536",
        "http://proxy.test:a",
        "http://proxy.test/x/..",
        "https://proxy.test?",
        "https://proxy.test#",
        "http://proxy.test\\",
        "http://proxy.test\t",
        "http://@proxy.test",
        "http://:secret-sentinel@proxy.test",
        "socks5://secret-sentinel@proxy.test",
    ] {
        let error = ProxyPolicy::parse(value).expect_err(value);
        assert!(!format!("{error} {error:?}").contains("secret-sentinel"));
    }
}

#[test]
fn proxy_parser_rejects_addresses_the_transport_would_silently_discard() {
    // URL syntax alone does not impose the HTTP transport's URI length limit.
    let input = format!("http://{}.invalid", "long-label.".repeat(7_000));
    assert!(ProxyPolicy::parse(&input).is_err());
}

// Run in a fresh test process: proxy environment is global and reqwest can cache
// its automatic matcher. Never change it in the parent test process.
#[tokio::test]
async fn proxy_request_child() {
    let Ok(target) = std::env::var("DX_TEST_PROXY_TARGET") else {
        return;
    };
    let policy = ProxyPolicy::parse(&std::env::var("DX_TEST_PROXY_POLICY").unwrap()).unwrap();
    let client = build_client_with_proxy(ClientPolicy::FIXED_ORIGIN, &policy).unwrap();
    let result = timeout(
        Duration::from_secs(5),
        client.get(target).bearer_auth("origin-secret").send(),
    )
    .await
    .expect("request deadline");

    if std::env::var_os("DX_TEST_PROXY_FAIL").is_some() {
        assert!(result.is_err());
    } else {
        assert_eq!(result.unwrap().status(), 200);
    }
}

fn child(target: &str, policy: &str) -> Command {
    let mut process = Command::new(std::env::current_exe().unwrap());
    process
        .env_clear()
        .args(["--exact", "proxy_tests::proxy_request_child", "--nocapture"])
        .env("DX_TEST_PROXY_TARGET", target)
        .env("DX_TEST_PROXY_POLICY", policy);
    process
}

async fn run(mut process: Command) {
    let output = tokio::task::spawn_blocking(move || process.output().unwrap())
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn proxy_http_routes() {
    let origin = FakeServer::start(vec![Reply::json("{}"); 4]).await;
    let proxy = FakeServer::start(vec![Reply::json("{}"); 2]).await;
    let target = format!("{}/test", origin.base_url());
    let address = proxy.base_url();

    for (policy, bypass, proxied) in [
        (address.as_str(), None, true),
        ("env", None, true),
        ("direct", None, false),
        (address.as_str(), Some("127.0.0.1"), false),
        ("env", Some("127.0.0.1"), false),
    ] {
        let (origin_before, proxy_before) = (origin.requests().len(), proxy.requests().len());
        let mut process = child(&target, policy);
        process.env(
            "http_proxy",
            if policy == "env" || policy == "direct" {
                &address
            } else {
                "http://127.0.0.1:0"
            },
        );
        if let Some(bypass) = bypass {
            process.env("no_proxy", bypass);
        }
        run(process).await;
        assert_eq!(proxy.requests().len(), proxy_before + usize::from(proxied));
        assert_eq!(
            origin.requests().len(),
            origin_before + usize::from(!proxied)
        );
    }
    assert!(proxy.requests().iter().all(|record| record.path == target));
    assert!(
        origin
            .requests()
            .iter()
            .all(|record| record.path == "/test")
    );

    // Reserve a loopback port without listening, so no other process can start a proxy there.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut process = child(&target, &format!("http://{}", socket.local_addr().unwrap()));
    process.env("DX_TEST_PROXY_FAIL", "1");
    run(process).await;
    assert_eq!(origin.requests().len(), 3);
}

#[tokio::test]
async fn proxy_connect_does_not_send_origin_credentials() {
    let proxy = FakeServer::start(vec![Reply::status(403, "{}")]).await;
    let mut process = child("https://destination.invalid:9443/test", &proxy.base_url());
    process.env("DX_TEST_PROXY_FAIL", "1");
    run(process).await;
    let requests = proxy.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "CONNECT");
    assert_eq!(requests[0].path, "destination.invalid:9443");
    assert!(
        !requests[0]
            .headers
            .iter()
            .any(|(_, value)| value.contains("origin-secret"))
    );
}

#[tokio::test]
async fn proxy_https_uses_tls_and_refuses_a_self_signed_peer() {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    // Self-signed loopback leaf and public test fixture key; never trusted by dx.
    const CERT: &[u8] = b"-----BEGIN CERTIFICATE-----
MIIBcjCCARmgAwIBAgIBATAKBggqhkjOPQQDAjAhMR8wHQYDVQQDDBZkeCBsb29w
YmFjayBwcm94eSB0ZXN0MCAXDTAwMDEwMTAwMDAwMFoYDzIxMjYwMTAxMDAwMDAw
WjAhMR8wHQYDVQQDDBZkeCBsb29wYmFjayBwcm94eSB0ZXN0MFkwEwYHKoZIzj0C
AQYIKoZIzj0DAQcDQgAEjzXYE4x/QsFH2XU4S2BpXnS2GhS3IJNgmisY89cAQPbe
2OSMZlWwvFs8JooRFZGlhG7VswnvVMk930EpPWbtkaNAMD4wDAYDVR0TAQH/BAIw
ADAPBgNVHREECDAGhwR/AAABMB0GA1UdDgQWBBT04uSFTW0GI6g6SS1yKo1BKrEv
UzAKBggqhkjOPQQDAgNHADBEAiAWDSl3KcUMQlsvd7ziDGsU/9z5tMeqzG/ZCwHn
VGqPYgIgNJKBqeHqBkmH7irkYvEMPIrG+Vm8WokHLJav/gmTPtA=
-----END CERTIFICATE-----
";
    const KEY: &[u8] = b"-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgAfpzoHxAgcAT4bI/
ek7WZVHuwUU0AlvnR42VNjokWcihRANCAASPNdgTjH9CwUfZdThLYGledLYaFLcg
k2CaKxjz1wBA9t7Y5IxmVbC8WzwmihEVkaWEbtWzCe9UyT3fQSk9Zu2R
-----END PRIVATE KEY-----
";
    let config = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from_pem_slice(CERT).unwrap()],
        PrivateKeyDer::from_pem_slice(KEY).unwrap(),
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut process = child(
        "http://destination.invalid/",
        &format!("https://{}", listener.local_addr().unwrap()),
    );
    process.env("DX_TEST_PROXY_FAIL", "1");
    let ((), ()) = tokio::join!(run(process), async {
        let (socket, _) = timeout(Duration::from_secs(4), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut socket = socket.into_std().unwrap();
        tokio::task::spawn_blocking(move || {
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut conn = rustls::ServerConnection::new(std::sync::Arc::new(config)).unwrap();
            let error = conn
                .complete_io(&mut socket)
                .expect_err("self-signed certificate must be refused");
            assert_eq!(
                error
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<rustls::Error>()),
                Some(&rustls::Error::AlertReceived(
                    rustls::AlertDescription::UnknownCA
                )),
                "{error:?}",
            );
        })
        .await
        .unwrap();
    });
}

#[tokio::test]
async fn proxy_socks5h_sends_destination_domain() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut process = child(
        "http://destination.invalid:8123/",
        &format!("socks5h://{}", listener.local_addr().unwrap()),
    );
    process.env("DX_TEST_PROXY_FAIL", "1");
    let ((), ()) = tokio::join!(run(process), async {
        timeout(Duration::from_secs(4), async {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert_eq!(socket.read_u8().await.unwrap(), 5);
            let mut methods = vec![0; socket.read_u8().await.unwrap().into()];
            socket.read_exact(&mut methods).await.unwrap();
            assert!(methods.contains(&0));
            socket.write_all(&[5, 0]).await.unwrap();
            let mut head = [0; 4];
            socket.read_exact(&mut head).await.unwrap();
            assert_eq!(head, [5, 1, 0, 3]);
            let mut domain = vec![0; socket.read_u8().await.unwrap().into()];
            socket.read_exact(&mut domain).await.unwrap();
            assert_eq!(domain, b"destination.invalid");
            assert_eq!(socket.read_u16().await.unwrap(), 8123);
        })
        .await
        .unwrap();
    });
}
