use wiremock::matchers::path;

use super::lazy_bedrock_oauth::{bedrock_rows, mount, mount_bedrock, oauth_rows, wire_rows};
use super::*;

#[tokio::test]
async fn static_bedrock_registration_and_worker_hosts() {
    let peer = loopback_peer().await;
    let gate = mount_bedrock(&peer).await;
    let rust = bedrock_rows(&peer, &gate).await;
    let wire = wire_rows(&peer).await;
    assert_eq!(wire.len(), 5);
    assert!(wire.iter().all(|row| row["valid"] == true));
    assert_eq!(
        rust.iter()
            .map(|row| row["stop"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["aborted", "error", "stop", "aborted", "stop", "stop"]
    );
    assert!(rust.iter().all(|row| row["body_detail"] == false));

    let mut hosts = serde_json::Map::new();
    if let Some(prepared) = std::env::var_os("OPI_PI_BEDROCK_HOSTS") {
        for host in ["node-static", "bun-standalone", "node-worker", "workerd"] {
            peer.reset().await;
            mount_bedrock(&peer).await;
            let upstream = observe_host(host, PathBuf::from(&prepared), &peer).await;
            let upstream_wire = wire_rows(&peer).await;
            if host == "workerd" {
                assert!(upstream_wire.is_empty());
            } else {
                assert_eq!(upstream_wire, wire, "{host} actual model requests");
                for (observed, expected) in
                    upstream["bedrock"].as_array().unwrap().iter().zip(&rust)
                {
                    let mut row = observed.clone();
                    row["body_detail"] = json!(false);
                    assert_eq!(&row, expected, "{host} stream behavior");
                }
            }
            hosts.insert(host.into(), json!({"run": upstream, "wire": upstream_wire}));
        }
    }
    println!(
        "BEDROCK_HOSTS_PAIR {}",
        json!({"rust": {"bedrock": rust, "wire": wire}, "pi": hosts})
    );
}

#[tokio::test]
async fn cloudflare_node_compat_lazy_registration() {
    let peer = loopback_peer().await;
    let gates = mount(&peer).await;
    let bedrock = bedrock_rows(&peer, &gates.bedrock).await;
    let oauth = oauth_rows(&peer, &gates.discovery).await;
    let wire = wire_rows(&peer).await;
    assert_eq!(wire.len(), 10);
    assert!(wire.iter().all(|row| row["valid"] == true));
    assert_eq!(bedrock[1]["statuses"], json!([503]));
    assert_eq!(bedrock[3]["stop"], "aborted");
    assert_eq!(oauth[0]["prompts"], 0);
    assert_eq!(oauth[2]["outcome"], "aborted");
    assert_eq!(oauth[5]["stored"], "rotated");
    assert!(
        bedrock
            .iter()
            .chain(&oauth)
            .all(|row| row["body_detail"] == false)
    );

    let mut pi = serde_json::Map::new();
    if let Some(prepared) = std::env::var_os("OPI_PI_WORKER_NODE_COMPAT") {
        for host in [
            "workerd-node-opaque",
            "workerd-node-browser",
            "workerd-node",
        ] {
            peer.reset().await;
            mount(&peer).await;
            let run = observe_host(host, PathBuf::from(&prepared), &peer).await;
            let requests = wire_rows(&peer).await;
            if host == "workerd-node" {
                assert_eq!(requests, wire, "Bedrock and OAuth through the same peer");
            }
            pi.insert(host.into(), json!({"run": run, "wire": requests}));
        }
    }
    println!(
        "WORKER_NODE_COMPAT_PAIR {}",
        json!({"rust": {"bedrock": bedrock, "oauth": oauth, "wire": wire}, "pi": pi})
    );
}

async fn observe_host(host: &'static str, programs: PathBuf, peer: &MockServer) -> Value {
    Mock::given(method("GET"))
        .and(path("/fixture/registered"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(peer)
        .await;
    let origin = peer.uri();
    let upstream = tokio::task::spawn_blocking(move || run_host(host, &programs, &origin))
        .await
        .unwrap();
    assert_eq!(
        peer.received_requests().await.unwrap()[0].url.path(),
        "/fixture/registered",
        "{host} sent traffic before registration finished"
    );
    upstream
}

fn run_host(host: &str, programs: &std::path::Path, peer: &str) -> Value {
    let output = pi_observer("observe_bedrock_hosts.mjs")
        .arg(host)
        .arg(programs)
        .arg(peer)
        .output()
        .expect("run isolated Pi host");
    assert!(
        output.status.success(),
        "{host}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("decode Pi host trace")
}
