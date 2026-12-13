use std::io::{self, Write};
use std::sync::Weak;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub(super) fn emit(value: Value) {
    let mut out = io::stdout().lock();
    writeln!(out, "SOAK {value}").unwrap();
    out.flush().unwrap();
}

pub(super) async fn checkpoint<T>(witnesses: &[Weak<T>], seconds: u64) -> Value {
    checkpoint_with_pool(witnesses, seconds, 0).await
}

pub(super) async fn checkpoint_with_pool<T>(
    witnesses: &[Weak<T>],
    seconds: u64,
    pool_tasks: usize,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        tokio::task::yield_now().await;
        let descriptors: Vec<_> = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| std::fs::read_link(entry.unwrap().path()).ok())
            .collect();
        let sockets: Vec<_> = descriptors
            .iter()
            .filter(|path| path.to_string_lossy().starts_with("socket:"))
            .collect();
        let tcp =
            ["/proc/net/tcp", "/proc/net/tcp6"].map(|file| std::fs::read_to_string(file).unwrap());
        let tcp_sockets = tcp
            .iter()
            .flat_map(|table| table.lines().skip(1))
            .filter_map(|line| line.split_whitespace().nth(9))
            .filter(|inode| {
                let link = format!("socket:[{inode}]");
                sockets.iter().any(|path| path.as_os_str() == link.as_str())
            })
            .count();
        let live = witnesses
            .iter()
            .filter(|weak| weak.strong_count() != 0)
            .count();
        let tasks = tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks();
        if (tasks <= pool_tasks && tcp_sockets == 0 && live == 0) || Instant::now() >= deadline {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let field = |name: &str| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix(name))
                    .unwrap()
                    .split_whitespace()
                    .next()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap()
            };
            return json!({"fd": descriptors.len() - 1, "sockets": sockets.len(), "tcp_sockets": tcp_sockets,
                "tasks": tasks, "rss": field("VmRSS:") * 1024, "threads": field("Threads:"),
                "witnesses": {"request_callbacks": witnesses.len()},
                "live": if live == 0 { json!({}) } else { json!({"request_callbacks": live}) }});
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
