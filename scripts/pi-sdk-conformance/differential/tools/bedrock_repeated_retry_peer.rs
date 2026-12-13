//! Loopback TLS peer for duplicate HTTP/2 Retry-After fields.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::{BodyExt as _, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

#[derive(Clone)]
struct Peer {
    fixture: Arc<Value>,
    success: Bytes,
    attempts: Arc<Mutex<BTreeMap<String, usize>>>,
}

impl Peer {
    async fn respond(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
        let (parts, body) = request.into_parts();
        assert_eq!(parts.version, hyper::Version::HTTP_2);
        let key = parts.headers["x-fixture-case"].to_str().unwrap();
        let (side, id) = key.split_once('/').unwrap();
        assert!(matches!(side, "pi" | "rust"));
        let step = self.fixture["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["id"] == id && step["repeatedStandard"] == true)
            .unwrap();
        assert_eq!(parts.method, hyper::Method::POST);
        let path = parts.uri.path();
        assert_eq!(
            path,
            format!("/model/{}/converse-stream", step["model"].as_str().unwrap())
        );
        assert!(
            parts.headers["authorization"]
                .to_str()
                .unwrap()
                .starts_with("AWS4-HMAC-SHA256 Credential=FIXTUREBEDROCK/")
        );
        assert_eq!(
            parts.headers["x-amz-security-token"],
            "fixture-only-session"
        );
        assert_eq!(parts.headers["x-amz-date"].as_bytes().len(), 16);
        let body = body.collect().await.unwrap().to_bytes();
        assert_eq!(
            parts.headers["x-amz-content-sha256"],
            format!("{:x}", Sha256::digest(&body))
        );
        let reply_index = {
            let mut attempts = self.attempts.lock().unwrap();
            let count = attempts.entry(key.into()).or_default();
            let index = *count;
            *count += 1;
            index
        };
        let reply = step["replies"][reply_index].as_str().unwrap();
        let (status, response) = match reply {
            "transient" => {
                let mut builder = Response::builder()
                    .status(503)
                    .header("content-type", "application/json")
                    .header("x-amzn-errortype", "ServiceUnavailableException")
                    .header("x-amzn-requestid", id);
                for field in step["retryHeaders"].as_array().unwrap() {
                    builder =
                        builder.header(field[0].as_str().unwrap(), field[1].as_str().unwrap());
                }
                (
                    503,
                    builder
                        .body(Full::new(Bytes::from_static(
                            br#"{"message":"fixture unavailable"}"#,
                        )))
                        .unwrap(),
                )
            }
            "ok" => (
                200,
                Response::builder()
                    .header("content-type", "application/vnd.amazon.eventstream")
                    .body(Full::new(self.success.clone()))
                    .unwrap(),
            ),
            other => panic!("unexpected HTTP/2 fixture reply {other}"),
        };
        let mut post = json!({
            "status": status, "reply": reply, "path": path, "httpVersion": "2.0",
            "body": serde_json::from_slice::<Value>(&body).unwrap(),
            "invocation": parts.headers["amz-sdk-invocation-id"].to_str().unwrap(),
            "attempt": parts.headers["amz-sdk-request"].to_str().unwrap(),
        });
        if status == 503 {
            let fields: Vec<_> = response
                .headers()
                .iter()
                .filter(|(name, _)| matches!(name.as_str(), "retry-after" | "x-amz-retry-after"))
                .map(|(name, value)| [name.as_str(), value.to_str().unwrap()])
                .collect();
            assert_eq!(
                fields
                    .iter()
                    .filter(|field| field[0] == "retry-after")
                    .count(),
                2
            );
            post["retryHeaders"] = json!(fields);
        }
        println!("{}", json!({"side": side, "id": id, "post": post}));
        response
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let [manifest, tls, success] = std::env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let tls = PathBuf::from(tls);
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from_pem_file(tls.join("server.pem")).unwrap()],
        PrivateKeyDer::from_pem_file(tls.join("server.key")).unwrap(),
    )
    .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let peer = Peer {
        fixture: Arc::new(serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap()),
        success: Bytes::from(serde_json::from_str::<Vec<u8>>(&success).unwrap()),
        attempts: Arc::default(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!(
        "{}",
        json!({"origin": format!("https://{}", listener.local_addr().unwrap())})
    );
    let mut done =
        tokio::task::spawn_blocking(|| std::io::stdin().read_line(&mut String::new()).unwrap());
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut done => break,
            result = connections.join_next(), if !connections.is_empty() => { result.unwrap().unwrap(); }
            incoming = listener.accept() => {
                let tcp = incoming.unwrap().0;
                let (acceptor, peer) = (acceptor.clone(), peer.clone());
                connections.spawn(async move {
                    let tls = acceptor.accept(tcp).await.unwrap();
                    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
                    let service = service_fn(move |request| {
                        let peer = peer.clone();
                        async move { Ok::<_, std::convert::Infallible>(peer.respond(request).await) }
                    });
                    hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(tls), service).await.unwrap();
                });
            }
        }
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(result) = connections.join_next().await {
            result.unwrap();
        }
    })
    .await
    .expect("HTTP/2 fixture clients released their connections");
}
