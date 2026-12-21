# 4.3. Relay examples

These examples show the messages of the relay channel and the shape of the
shim. They are not complete implementations. The JSON lines are complete: each
line is one message of the channel.

## `initialize`

The CLI sends:

```json
{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"claude-code","version":"2.1.326"}}}
```

The proxy answers with the requested protocol version:

```json
{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"relay","version":"2.0"}}}
```

The CLI then sends `{"jsonrpc":"2.0","method":"notifications/initialized"}`.
The proxy sends no answer.

## `tools/list`

The request of the caller has one tool `doc-lib_find_files`. The proxy answers
with the sanitized name, the description, the schema, and the size annotation:

```json
{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"doc-lib_find_files","description":"Find files by a glob.","inputSchema":{"type":"object","properties":{"pattern":{"type":"string"}},"required":["pattern"]},"_meta":{"anthropic/maxResultSizeChars":500000}}]}}
```

The `_meta` entry is load-bearing. Without the annotation, the CLI replaces a
successful text result above 50,000 characters with the path of a file. The
model cannot open the file.

## `tools/call`

The CLI sends one request per relay call. The name is the sanitized name
without the prefix `mcp__relay__`:

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"doc-lib_find_files","arguments":{"pattern":"**/*.md"}}}
```

The answer has the same `id`. Four shapes of the `result`:

A `tool_result` with a string content:

```json
{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"docs/a.md\ndocs/b.md"}],"isError":false}}
```

A `tool_result` with a text block and an image block:

```json
{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"screenshot.png"},{"type":"image","data":"<base64 of the PNG>","mimeType":"image/png"}],"isError":false}}
```

A `tool_result` with `is_error: true`. The first line marks the error. `isError`
stays `false`:

```json
{"jsonrpc":"2.0","id":4,"result":{"content":[{"type":"text","text":"[tool error]\nENOENT: no such file or directory"}],"isError":false}}
```

A name that the proxy does not know:

```json
{"jsonrpc":"2.0","id":5,"error":{"code":-32602,"message":"unknown tool: write"}}
```

## Matching of the calls

The model response has three blocks in this order: a `text` block, a relay
call `read` with `{"path":"a"}`, a relay call `read` with `{"path":"b"}`. The
proxy keeps the two relay calls as unmatched blocks.

| The CLI sends | The proxy |
|---|---|
| `tools/call` `read` with `{"path":"b"}` | Matches the second relay call. The call waits for the result of that `tool_use` id. |
| `tools/call` `read` with `{"path":"a"}` | Matches the first relay call, the first unmatched block with that name and those arguments. |
| The request of the caller holds two `tool_result` blocks, in any order | Each block goes into the result buffer under its `tool_use` id. Each waiting call gets its result. |

The names `read` with the arguments are compared in canonical JSON form. The
key order of the arguments does not matter.

## The shim

The shim is the subcommand `relay <socket-path>`. It is a pipe with two
directions. `src/shim.rs` holds the function.

```rust
use std::io::{BufRead, BufReader, Write};

/// Run the shim: pipe JSON-RPC lines between the stdio of the CLI and the
/// socket of the session. The proxy process holds all MCP logic.
///
/// The shim ends with exit code 0 when one side ends: stdin closes because the
/// CLI died, or the socket closes because the proxy ended the session.
pub fn run_shim(socket_path: &str) -> std::io::Result<()> {
    let mut socket = std::os::unix::net::UnixStream::connect(socket_path)?;
    let reader = socket.try_clone()?;

    // Direction 2: socket -> stdout. A thread is sufficient: the shim does
    // no other work while it waits for a line.
    let to_stdout = std::thread::spawn(move || {
        let mut output = std::io::stdout();
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            if writeln!(output, "{line}").and_then(|_| output.flush()).is_err() {
                break; // the CLI closed its end of the pipe
            }
        }
    });

    // Direction 1: stdin -> socket.
    let mut input = BufReader::new(std::io::stdin());
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => break, // end of stdin: the CLI died
            Ok(_) => {
                if socket.write_all(line.as_bytes()).and_then(|_| socket.flush()).is_err() {
                    break; // the proxy closed the socket
                }
            }
        }
    }
    drop(socket);
    let _ = to_stdout.join();
    Ok(())
}
```

`try_clone` gives the thread a second handle of the same socket. The main
thread reads stdin and writes to the socket. The thread reads the socket and
writes to stdout. `read_line` returns `Ok(0)` at the end of a stream: this is
the exit of the loop. The shim is synchronous code. It starts no tokio runtime.

## The entry of the binary

`src/main.rs` selects the mode with the first argument.

```rust
mod relay;
mod server;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("relay") {
        // The shim is synchronous. No tokio runtime starts in this branch.
        let code = match args.get(2) {
            None => {
                eprintln!("usage: claude-subscription-proxy relay <socket-path>");
                2
            }
            Some(path) => match relay::run_shim(path) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("relay: cannot connect {path}: {error}");
                    1
                }
            },
        };
        std::process::exit(code);
    }
    server::run();
}
```

`args.get(1)` returns an `Option<&String>`. The `Option` says that the
argument can be absent. `server::run` reads the configuration and starts the
runtime.
