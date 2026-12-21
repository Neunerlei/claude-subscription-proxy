//! Integration tests of the `relay` subcommand through the real binary:
//! the usage error (exit code 2, the smoke test of the Dockerfile), the
//! pipe of one JSON-RPC line in both directions, the connect failure
//! (exit code 1 with one line on stderr), and the two end orders of the
//! contract: stdin ends first, or the socket ends first.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// The real binary of the crate.
fn proxy_bin() -> &'static str {
    env!("CARGO_BIN_EXE_claude-subscription-proxy")
}

/// A spawned `relay` child of the real binary, with piped stdio.
async fn spawn_relay(socket_path: &std::path::Path) -> tokio::process::Child {
    tokio::process::Command::new(proxy_bin())
        .arg("relay")
        .arg(socket_path.display().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // A failed assert in the parent must not leave the child behind.
        .kill_on_drop(true)
        .spawn()
        .expect("spawn the relay child")
}

/// Wait for the exit of the child within five seconds.
async fn exit_within_five_seconds(child: &mut tokio::process::Child) -> std::process::ExitStatus {
    tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("the shim must end within five seconds")
        .expect("wait for the relay child")
}

/// Read one line from the child's stdout, bounded.
async fn read_child_line(stdout: &mut BufReader<tokio::process::ChildStdout>) -> String {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
        .await
        .expect("the line must arrive in time")
        .expect("read the line of the child");
    line
}

#[tokio::test]
async fn relay_without_a_path_exits_2() {
    let output = tokio::process::Command::new(proxy_bin())
        .arg("relay")
        .output()
        .await
        .expect("run the binary");
    assert_eq!(
        output.status.code(),
        Some(2),
        "the usage error exits 2 (the Dockerfile smoke test): {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.trim(),
        "usage: claude-subscription-proxy relay <socket-path>",
        "stderr: {stderr}"
    );
}

#[tokio::test]
async fn relay_pipes_a_line_and_exits_0_when_stdin_ends() {
    // The end that comes first: stdin ends (the CLI died) while the proxy
    // side stays open. One line travels in each direction before that.
    let directory = tempfile::tempdir().expect("a temporary directory");
    let socket_path = directory.path().join("relay.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind the socket");
    let mut child = spawn_relay(&socket_path).await;

    // The shim connects before it reads stdin.
    let (connection, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("the shim must connect in time")
        .expect("accept the shim connection");

    // Direction 1 (stdin -> socket): one JSON-RPC request line.
    let request_line = r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}"#;
    let stdin = child.stdin.as_mut().expect("piped stdin of the child");
    stdin
        .write_all(format!("{request_line}\n").as_bytes())
        .await
        .expect("write the request line");
    stdin.flush().await.expect("flush stdin");
    let mut reader = BufReader::new(connection);
    let mut forwarded = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut forwarded))
        .await
        .expect("the forwarded line must arrive in time")
        .expect("read the forwarded line");
    assert_eq!(
        forwarded.trim_end(),
        request_line,
        "the stdin line reaches the socket verbatim"
    );

    // Direction 2 (socket -> stdout): the answer line, read by the child
    // while the socket stays open.
    let response_line = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
    let mut connection = reader.into_inner();
    connection
        .write_all(format!("{response_line}\n").as_bytes())
        .await
        .expect("write the response line");
    connection.flush().await.expect("flush the socket");
    let mut child_stdout = BufReader::new(child.stdout.take().expect("piped stdout of the child"));
    let line = read_child_line(&mut child_stdout).await;
    assert!(
        line.contains(response_line),
        "the stdout of the child holds the answer: {line:?}"
    );

    // stdin ends first; the socket stays open. Exit 0 within five seconds.
    drop(child.stdin.take());
    let status = exit_within_five_seconds(&mut child).await;
    assert_eq!(
        status.code(),
        Some(0),
        "the shim exits 0 when stdin ends (status: {:?})",
        status
    );
}

#[tokio::test]
async fn relay_exits_0_when_the_socket_ends_first() {
    // The end that comes first: the socket ends (the proxy ended the run)
    // while stdin stays open. The shim must not wait for the stdin end.
    let directory = tempfile::tempdir().expect("a temporary directory");
    let socket_path = directory.path().join("relay.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind the socket");
    let mut child = spawn_relay(&socket_path).await;

    let (connection, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("the shim must connect in time")
        .expect("accept the shim connection");

    // One line in each direction, so the pipe is proven live before the
    // end.
    let request_line = r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}"#;
    let stdin = child.stdin.as_mut().expect("piped stdin of the child");
    stdin
        .write_all(format!("{request_line}\n").as_bytes())
        .await
        .expect("write the request line");
    stdin.flush().await.expect("flush stdin");
    let mut reader = BufReader::new(connection);
    let mut forwarded = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut forwarded))
        .await
        .expect("the forwarded line must arrive in time")
        .expect("read the forwarded line");
    assert_eq!(forwarded.trim_end(), request_line);

    let response_line = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
    let mut connection = reader.into_inner();
    connection
        .write_all(format!("{response_line}\n").as_bytes())
        .await
        .expect("write the response line");
    let mut child_stdout = BufReader::new(child.stdout.take().expect("piped stdout of the child"));
    let line = read_child_line(&mut child_stdout).await;
    assert!(line.contains(response_line), "answer: {line:?}");

    // The socket ends first; stdin stays open. Exit 0 within five seconds.
    drop(connection);
    drop(listener);
    let status = exit_within_five_seconds(&mut child).await;
    assert_eq!(
        status.code(),
        Some(0),
        "the shim exits 0 when the socket ends (status: {:?})",
        status
    );
}

#[tokio::test]
async fn relay_to_a_missing_socket_exits_1() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let missing = directory.path().join("no-such.sock");
    let output = tokio::process::Command::new(proxy_bin())
        .arg("relay")
        .arg(missing.display().to_string())
        .output()
        .await
        .expect("run the binary");
    assert_eq!(
        output.status.code(),
        Some(1),
        "a failed connect exits 1: {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .trim()
            .starts_with(&format!("relay: cannot connect {}", missing.display())),
        "stderr: {stderr}"
    );
}
