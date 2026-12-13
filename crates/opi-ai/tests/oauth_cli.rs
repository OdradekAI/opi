//! Native development OAuth command, including its stdio and file boundary.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn run(dir: &Path, args: &[&str], input: &[u8], host: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_opi-ai"));
    command.args(args).current_dir(dir).env_clear();
    for name in ["SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    if let Some(host) = host {
        command
            .env("KIMI_CODE_OAUTH_HOST", host)
            .env("KIMI_OAUTH_HOST", "http://127.0.0.1:1");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn lists_only_oauth_providers_and_keeps_stdout_for_success() {
    let dir = tempfile::tempdir().unwrap();
    let listed = run(dir.path(), &["list", "ignored"], b"", None);
    assert_eq!(listed.status.code(), Some(0));
    assert!(listed.stderr.is_empty());
    assert_eq!(
        String::from_utf8(listed.stdout.clone())
            .unwrap()
            .lines()
            .map(|line| line.split_once(' ').unwrap().0)
            .collect::<Vec<_>>(),
        [
            "anthropic",
            "github-copilot",
            "kimi-coding",
            "meta",
            "openai",
            "openai-codex",
            "openrouter",
            "radius",
            "xai",
        ],
    );
    let help = run(dir.path(), &["--help"], b"", None);
    assert_eq!(help.status.code(), Some(0));
    assert!(help.stderr.is_empty());
    assert!(
        help.stdout
            .starts_with(b"Usage: opi-ai <command> [provider]\n")
    );
    let rows = String::from_utf8(listed.stdout).unwrap();
    for row in rows.lines() {
        assert!(String::from_utf8_lossy(&help.stdout).contains(&format!("  {row}\n")));
    }
    assert!(rows.contains("openai-codex         OpenAI Codex\n"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn argument_errors_and_end_of_input_are_distinct() {
    let dir = tempfile::tempdir().unwrap();
    for (args, stderr) in [
        (
            &["--version"][..],
            &b"Error: Unknown command: --version\n"[..],
        ),
        (
            &["login", "azure"],
            &b"Error: Unknown provider: azure\n"[..],
        ),
        (
            &["login", "anthropic", "--browser", "--no-browser"],
            &b"Error: Use either --browser or --no-browser\n"[..],
        ),
    ] {
        let rejected = run(dir.path(), args, b"", None);
        assert_eq!(rejected.status.code(), Some(1));
        assert!(rejected.stdout.is_empty());
        assert_eq!(rejected.stderr, stderr);
    }

    let eof = run(dir.path(), &["login"], b"9", None);
    let invalid = run(dir.path(), &["login"], b"99\r", None);
    assert_eq!(eof.status.code(), Some(0));
    assert!(eof.stderr.is_empty());
    assert!(eof.stdout.ends_with(b"Enter number (1-9): "));
    assert_eq!(invalid.status.code(), Some(1));
    assert_eq!(invalid.stdout, eof.stdout);
    assert_eq!(invalid.stderr, b"Error: Unknown provider: \n");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn terminal_device_login_follows_requests_and_merges_the_file() {
    let peer = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/oauth/device_authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "synthetic-device",
            "user_code": "CLI-1234",
            "verification_uri": "http://127.0.0.1/approve",
            "verification_uri_complete": "http://127.0.0.1/approve?user_code=CLI-1234",
            "interval": 1,
            "expires_in": 15,
        })))
        .expect(1)
        .mount(&peer)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "synthetic-access",
            "refresh_token": "synthetic-refresh",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&peer)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("auth.json");
    std::fs::write(&file, br#"{"other":{"extra":[1,2]}}"#).unwrap();
    let work = dir.path().to_owned();
    let host = peer.uri();
    let result =
        tokio::task::spawn_blocking(move || run(&work, &["login"], b" +03suffix\r\n", Some(&host)))
            .await
            .unwrap();
    assert_eq!(result.status.code(), Some(0), "{:?}", result.stderr);
    assert!(result.stderr.is_empty());
    assert!(result.stdout.ends_with(
        b"Enter number (1-9): \nOpen this URL in your browser:\nhttp://127.0.0.1/approve?user_code=CLI-1234\nEnter code: CLI-1234\n\nCredentials saved to auth.json\n",
    ));
    assert!(!String::from_utf8_lossy(&result.stdout).contains("synthetic-"));
    let saved: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(saved["other"]["extra"], json!([1, 2]));
    assert_eq!(saved["kimi-coding"]["type"], "oauth");
    assert_eq!(saved["kimi-coding"]["access"], "synthetic-access");
    assert_eq!(saved["kimi-coding"]["refresh"], "synthetic-refresh");
    let expiry = saved["kimi-coding"]["expires"].as_i64().unwrap();
    let now = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
    assert!((now + 3_590_000..now + 3_610_000).contains(&expiry));

    peer.verify().await;
    let requests = peer.received_requests().await.unwrap();
    assert_eq!(requests[0].url.path(), "/api/oauth/device_authorization");
    assert_eq!(requests[1].url.path(), "/api/oauth/token");
    let token_form = String::from_utf8_lossy(&requests[1].body);
    assert!(token_form.contains("device_code=synthetic-device&grant_type=urn%3Aietf"));
}
