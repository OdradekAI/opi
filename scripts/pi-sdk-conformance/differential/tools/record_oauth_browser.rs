//! Fixture for an isolated launcher PATH. It only records what the CLI passed.

fn main() -> std::io::Result<()> {
    let output =
        std::env::var_os("OPI_OAUTH_LAUNCH_RECORD").expect("isolated launcher output path");
    let args: Vec<_> = std::env::args().skip(1).collect();
    let mut lines = vec![std::env::current_dir()?.display().to_string()];
    lines.extend(args);
    std::fs::write(output, lines.join("\n") + "\n")
}
