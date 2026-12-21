//! Integration tests of the shim: one JSON-RPC line through the pipe in
//! both directions, over a real Unix socket and a real child process — and
//! the two end orders of the contract: stdin ends first (the CLI died), or
//! the socket ends first (the proxy ended the run). The shim must exit 0 at
//! whichever end comes first and must not wait for the other.
//!
//! The shim blocks, so the tests start it in a child process: the test
//! binary re-spawns itself with the socket path in an environment variable.
//! In the child, the test runs `run_shim` and returns; the parent drives
//! the socket and the stdio of the child.
//!
//! Rust concept: `std::env::current_exe` as the re-entry into the same test
//! binary, and tokio's async Unix socket and process I/O on the parent side.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// The environment variable that tells the child process to run the shim.
const SOCKET_ENV: &str = "SHIM_TEST_SOCKET";

/// Run `run_shim` against the socket when the test binary is re-entered as
/// the child.
async fn child_mode() -> bool {
    match std::env::var(SOCKET_ENV) {
        Ok(socket_path) => {
            if let Err(error) = claude_subscription_proxy::shim::run_shim(&socket_path) {
                eprintln!("run_shim failed: {error}");
                std::process::exit(1);
            }
            true
        }
        Err(_) => false,
    }
}

/// Spawn this test binary as the shim child: the test named `test` runs
/// alone, takes the child-mode branch above and serves the socket.
async fn spawn_shim_child(test: &str, socket_path: &std::path::Path) -> tokio::process::Child {
    tokio::process::Command::new(std::env::current_exe().expect("path of the test binary"))
        .arg(test)
        // Without this the harness captures the shim's stdout and the
        // parent cannot read the forwarded line while the child runs.
        .arg("--nocapture")
        .env(SOCKET_ENV, socket_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // A failed assert in the parent must not leave the child behind.
        .kill_on_drop(true)
        .spawn()
        .expect("spawn the shim child")
}

/// Read the lines of the child's stdout until one carries `needle`. The
/// test harness writes its own lines into the same pipe (with
/// `--nocapture`), so the forwarded line is found by content.
async fn read_line_with_needle(
    stdout: &mut BufReader<tokio::process::ChildStdout>,
    needle: &str,
) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the line with the answer must arrive within five seconds"
        );
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), stdout.read_line(&mut line))
            .await
            .expect("the line must arrive in time")
            .expect("read the line of the child");
        if line.contains(needle) {
            return line;
        }
    }
}

/// Wait for the exit of the child within five seconds.
async fn exit_within_five_seconds(child: &mut tokio::process::Child) -> std::process::ExitStatus {
    tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("the shim must end within five seconds")
        .expect("wait for the shim child")
}

#[tokio::test]
async fn shim_ends_when_stdin_ends_first() {
    if child_mode().await {
        return;
    }

    let directory = tempfile::tempdir().expect("temporary directory");
    let socket_path = directory.path().join("relay-test.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind the socket");
    let mut child = spawn_shim_child("shim_ends_when_stdin_ends_first", &socket_path).await;

    let (connection, _) = listener.accept().await.expect("accept the shim connection");
    let mut reader = BufReader::new(connection);

    // Direction 1 (stdin -> socket): one JSON-RPC request line.
    let request = r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}"#;
    let stdin = child.stdin.as_mut().expect("piped stdin of the child");
    stdin
        .write_all(format!("{request}\n").as_bytes())
        .await
        .expect("write the request line");
    stdin.flush().await.expect("flush stdin");
    let mut forwarded = String::new();
    reader
        .read_line(&mut forwarded)
        .await
        .expect("read the forwarded line");
    assert_eq!(
        forwarded.trim_end(),
        request,
        "the stdin line reaches the socket verbatim"
    );

    // Direction 2 (socket -> stdout): the answer line, still read by the
    // child while the socket stays open.
    let response = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
    let mut connection = reader.into_inner();
    connection
        .write_all(format!("{response}\n").as_bytes())
        .await
        .expect("write the response line");
    connection.flush().await.expect("flush the response");
    let mut child_stdout = BufReader::new(child.stdout.take().expect("piped stdout of the child"));
    let line = read_line_with_needle(&mut child_stdout, response).await;
    assert!(line.contains(response), "stdout holds the answer: {line:?}");

    // The end that comes FIRST here: stdin ends (the CLI died), while the
    // proxy side stays open. The shim must end with code 0 within five
    // seconds — what `test_handshake_list_call_capture_withhold` asserts
    // with "stdin EOF ends the shim".
    drop(child.stdin.take());
    let status = exit_within_five_seconds(&mut child).await;
    assert_eq!(
        status.code(),
        Some(0),
        "the shim exits 0 when stdin ends (status: {:?})",
        status
    );
}

/// The last output of a CLI can end without its newline. The shim sends
/// that partial line as ONE line, with the newline added, so the proxy
/// reads a complete line — this is what the doc comment of `run_shim`
/// promises, checked on the socket.
#[tokio::test]
async fn a_partial_last_line_arrives_as_one_line() {
    if child_mode().await {
        return;
    }

    let directory = tempfile::tempdir().expect("temporary directory");
    let socket_path = directory.path().join("relay-test.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind the socket");
    let mut child = spawn_shim_child("a_partial_last_line_arrives_as_one_line", &socket_path).await;

    let (connection, _) = listener.accept().await.expect("accept the shim connection");

    // The CLI's last output without a newline, then the end of stdin.
    let stdin = child.stdin.as_mut().expect("piped stdin of the child");
    stdin
        .write_all(b"partial last output without a newline")
        .await
        .expect("write the partial line");
    drop(child.stdin.take());

    // The proxy side receives the partial as one line, newline included.
    let mut reader = BufReader::new(connection);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("the partial line must arrive in time")
        .expect("read the partial line");
    assert_eq!(
        line, "partial last output without a newline\n",
        "the partial arrives as one terminated line: {line:?}"
    );

    // The shim then ends with code 0.
    let status = exit_within_five_seconds(&mut child).await;
    assert_eq!(status.code(), Some(0), "status: {:?}", status);
}

#[tokio::test]
async fn shim_ends_when_the_socket_ends_first() {
    if child_mode().await {
        return;
    }

    let directory = tempfile::tempdir().expect("temporary directory");
    let socket_path = directory.path().join("relay-test.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind the socket");
    let mut child = spawn_shim_child("shim_ends_when_the_socket_ends_first", &socket_path).await;

    let (connection, _) = listener.accept().await.expect("accept the shim connection");
    let mut reader = BufReader::new(connection);

    // One line travels in each direction before the end.
    let request = r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}"#;
    let stdin = child.stdin.as_mut().expect("piped stdin of the child");
    stdin
        .write_all(format!("{request}\n").as_bytes())
        .await
        .expect("write the request line");
    stdin.flush().await.expect("flush stdin");
    let mut forwarded = String::new();
    reader
        .read_line(&mut forwarded)
        .await
        .expect("read the forwarded line");
    assert_eq!(
        forwarded.trim_end(),
        request,
        "the stdin line reaches the socket verbatim"
    );

    let response = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
    let mut connection = reader.into_inner();
    connection
        .write_all(format!("{response}\n").as_bytes())
        .await
        .expect("write the response line");
    let mut child_stdout = BufReader::new(child.stdout.take().expect("piped stdout of the child"));
    let line = read_line_with_needle(&mut child_stdout, response).await;
    assert!(line.contains(response), "stdout holds the answer: {line:?}");

    // The end that comes FIRST here: the socket ends (the proxy ended the
    // run), while stdin stays open. The shim must end with code 0 within
    // five seconds and must not wait for the stdin end.
    drop(connection);
    drop(listener);
    let status = exit_within_five_seconds(&mut child).await;
    assert_eq!(
        status.code(),
        Some(0),
        "the shim exits 0 when the socket ends (status: {:?})",
        status
    );
    // stdin stays open until the child is reaped, then goes with it.
}

#[tokio::test]
async fn shim_pipes_both_ways() {
    if child_mode().await {
        return;
    }

    // Parent mode: bind the socket, start the shim in a child process, and
    // drive one line through each direction of the pipe. The end that
    // comes first is the stdin end (the CLI died); the proxy side stays
    // open — the order of the contract, not the reverse one.
    let directory = tempfile::tempdir().expect("temporary directory");
    let socket_path = directory.path().join("relay-test.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind the socket");

    // The name of this test as the filter argument: the child runs this one
    // test alone, which takes the child-mode branch above.
    let mut child = spawn_shim_child("shim_pipes_both_ways", &socket_path).await;

    // The shim connects once, before it reads stdin.
    let (connection, _) = listener.accept().await.expect("accept the shim connection");

    // Direction 1 (stdin -> socket): one JSON-RPC request line.
    let request = r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}"#;
    let stdin = child.stdin.as_mut().expect("piped stdin of the child");
    stdin
        .write_all(request.as_bytes())
        .await
        .expect("write the request line");
    stdin.write_all(b"\n").await.expect("write the line break");
    stdin.flush().await.expect("flush stdin");

    // The shim forwards the line verbatim, with the line break.
    let mut reader = BufReader::new(connection);
    let mut forwarded = String::new();
    reader
        .read_line(&mut forwarded)
        .await
        .expect("read the forwarded line from the socket");
    assert_eq!(
        forwarded.trim_end(),
        request,
        "the stdin line reaches the socket verbatim"
    );

    // Direction 2 (socket -> stdout): the answer line, read by the child
    // while the socket stays open.
    let response = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
    let mut connection = reader.into_inner();
    connection
        .write_all(response.as_bytes())
        .await
        .expect("write the response line");
    connection
        .write_all(b"\n")
        .await
        .expect("write the line break");
    connection.flush().await.expect("flush the socket");
    let mut child_stdout = BufReader::new(child.stdout.take().expect("piped stdout of the child"));
    let line = read_line_with_needle(&mut child_stdout, response).await;
    assert!(
        line.contains(response),
        "the stdout of the child holds the response line: {line:?}"
    );

    // The stdin end comes first; the proxy side stays open.
    drop(child.stdin.take());
    let status = exit_within_five_seconds(&mut child).await;
    assert_eq!(
        status.code(),
        Some(0),
        "the shim exits 0 when stdin ends (status: {:?})",
        status
    );
}
