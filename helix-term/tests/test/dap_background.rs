use std::{sync::Arc, time::Duration};

use helix_core::syntax::config::{DebugAdapterConfig, DebuggerQuirks};
use helix_dap::Payload;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::tcp::OwnedWriteHalf,
    sync::Mutex,
};

use super::helpers::AppBuilder;

async fn read_request(reader: &mut (impl AsyncBufRead + Unpin)) -> anyhow::Result<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        anyhow::ensure!(
            reader.read_line(&mut line).await? != 0,
            "adapter disconnected"
        );
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length: ") {
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let mut body = vec![0; length.ok_or_else(|| anyhow::anyhow!("missing length"))?];
    reader.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body)?)
}

async fn reply(
    writer: &Arc<Mutex<OwnedWriteHalf>>,
    request: &Value,
    body: Value,
) -> anyhow::Result<()> {
    let response = json!({"type":"response", "seq":1, "request_seq":request["seq"], "command":request["command"], "success":true, "body":body}).to_string();
    writer
        .lock()
        .await
        .write_all(format!("Content-Length: {}\r\n\r\n{response}", response.len()).as_bytes())
        .await?;
    Ok(())
}

fn thread_id(value: isize) -> helix_dap::ThreadId {
    serde_json::from_value(json!(value)).unwrap()
}

fn event(name: &str, body: Value) -> Payload {
    serde_json::from_value(json!({"type":"event", "event":name, "body":body})).unwrap()
}

type AdapterRequest = (Value, Arc<Mutex<OwnedWriteHalf>>);
type RequestStream = tokio::sync::mpsc::UnboundedReceiver<AdapterRequest>;

fn adapter_config() -> DebugAdapterConfig {
    DebugAdapterConfig {
        name: "test".into(),
        transport: "tcp".into(),
        command: String::new(),
        args: Vec::new(),
        port_arg: None,
        templates: Vec::new(),
        quirks: DebuggerQuirks::default(),
    }
}

async fn listening_adapter() -> anyhow::Result<(
    std::net::SocketAddr,
    RequestStream,
    tokio::task::JoinHandle<anyhow::Result<()>>,
)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (requests_tx, requests) = tokio::sync::mpsc::unbounded_channel();
    let adapter = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let (reader, writer) = stream.into_split();
        let writer = Arc::new(Mutex::new(writer));
        let mut reader = BufReader::new(reader);
        loop {
            let request = read_request(&mut reader).await?;
            if request["command"] == "initialize" {
                reply(
                    &writer,
                    &request,
                    json!({"supportsConfigurationDoneRequest":true}),
                )
                .await?;
            } else if requests_tx.send((request, writer.clone())).is_err() {
                break;
            }
        }
        Ok::<_, anyhow::Error>(())
    });
    Ok((address, requests, adapter))
}

async fn test_adapter() -> anyhow::Result<(
    helix_term::application::Application,
    helix_dap::registry::DebugAdapterId,
    RequestStream,
    tokio::task::JoinHandle<anyhow::Result<()>>,
)> {
    let (address, requests, adapter) = listening_adapter().await?;
    let mut app = AppBuilder::new().build()?;
    let config = adapter_config();
    let id = app
        .editor
        .debug_adapters
        .start_client(Some(address), &config, false)
        .await?;
    app.editor.debug_adapters.set_active_client(id);
    Ok((app, id, requests, adapter))
}

#[tokio::test(flavor = "multi_thread")]
async fn stopped_events_remain_responsive_and_pending_resume_cannot_replace_new_stop(
) -> anyhow::Result<()> {
    let (mut app, id, mut requests, adapter) = test_adapter().await?;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            app.editor.handle_debugger_message(
                id,
                event(
                    "stopped",
                    json!({"reason":"breakpoint", "threadId":7, "allThreadsStopped":true})
                )
            )
        )
        .await?
    );
    let first = tokio::time::timeout(Duration::from_secs(1), requests.recv())
        .await?
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(1), requests.recv())
        .await?
        .unwrap();
    assert_eq!(
        [&first.0, &second.0]
            .iter()
            .filter(|request| request["command"] == "stackTrace")
            .count(),
        1
    );
    helix_view::handlers::dap::select_thread_id(&mut app.editor, thread_id(7), true);
    assert!(
        tokio::time::timeout(Duration::from_millis(25), requests.recv())
            .await
            .is_err(),
        "thread selection duplicated pending stack request"
    );

    let old_guard = {
        let client = app.editor.debug_adapters.get_client_mut(id).unwrap();
        client.begin_resume();
        client.stop_guard()
    };
    for (request, writer) in [first, second] {
        let body = if request["command"] == "stackTrace" {
            json!({"stackFrames":[{"id":1,"name":"old","line":1,"column":1}]})
        } else {
            json!({"threads":[{"id":7,"name":"old thread"}]})
        };
        reply(&writer, &request, body).await?;
    }
    app.editor
        .handle_debugger_message(id, event("stopped", json!({"reason":"step", "threadId":9})))
        .await;
    assert!(
        !old_guard.is_current(),
        "new stop invalidates the outstanding resume response"
    );
    let (request, writer) = tokio::time::timeout(Duration::from_secs(1), requests.recv())
        .await?
        .unwrap();
    assert_eq!(request["command"], "stackTrace");
    assert_eq!(request["arguments"]["threadId"], 9);
    reply(
        &writer,
        &request,
        json!({"stackFrames":[{"id":2,"name":"current","line":1,"column":1}]}),
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !app
            .editor
            .debug_adapters
            .get_client(id)
            .unwrap()
            .stack_frames
            .contains_key(&thread_id(9))
        {
            let event = app.editor.wait_event().await;
            app.handle_editor_event(event).await;
        }
    })
    .await?;
    let client = app.editor.debug_adapters.get_client(id).unwrap();
    assert_eq!(client.thread_id, Some(thread_id(9)));
    assert_eq!(client.active_frame, Some(0));
    assert!(!client.stack_frames.contains_key(&thread_id(7)));
    assert_eq!(client.stack_frames[&thread_id(9)][0].name, "current");
    adapter.abort();
    Ok(())
}

async fn next_request(
    app: &mut helix_term::application::Application,
    requests: &mut RequestStream,
) -> anyhow::Result<AdapterRequest> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                request = requests.recv() => return request.ok_or_else(|| anyhow::anyhow!("adapter closed")),
                event = app.editor.wait_event() => { app.handle_editor_event(event).await; }
            }
        }
    }).await?
}

#[tokio::test(flavor = "multi_thread")]
async fn breakpoint_updates_coalesce_and_configuration_waits_for_every_path() -> anyhow::Result<()>
{
    use helix_view::editor::Breakpoint;
    use std::path::PathBuf;
    let (mut app, id, mut requests, adapter) = test_adapter().await?;
    let path = PathBuf::from("first.rs");
    let other_path = PathBuf::from("second.rs");
    for path in [&path, &other_path] {
        app.editor.breakpoints.insert(
            path.clone(),
            vec![Breakpoint {
                line: 2,
                ..Default::default()
            }],
        );
    }
    let started = tokio::time::Instant::now();
    assert!(
        app.editor
            .handle_debugger_message(id, event("initialized", Value::Null))
            .await
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "initialization waited on an adapter reply"
    );
    let mut first = next_request(&mut app, &mut requests).await?;
    let mut other = next_request(&mut app, &mut requests).await?;
    if first.0["arguments"]["source"]["path"] != "first.rs" {
        std::mem::swap(&mut first, &mut other);
    }
    assert_eq!(first.0["command"], "setBreakpoints");
    assert_eq!(other.0["arguments"]["source"]["path"], "second.rs");

    // Remove, then add a different breakpoint while the adapter still holds the first set.
    app.editor.breakpoints.get_mut(&path).unwrap().clear();
    app.editor.sync_breakpoints(id, path.clone())?;
    app.editor
        .breakpoints
        .get_mut(&path)
        .unwrap()
        .push(Breakpoint {
            line: 8,
            ..Default::default()
        });
    app.editor.sync_breakpoints(id, path.clone())?;
    assert!(
        tokio::time::timeout(Duration::from_millis(30), requests.recv())
            .await
            .is_err()
    );
    reply(
        &first.1,
        &first.0,
        json!({"breakpoints":[{"line":4,"id":1,"verified":true}]}),
    )
    .await?;
    let latest = next_request(&mut app, &mut requests).await?;
    assert_eq!(latest.0["command"], "setBreakpoints");
    assert_eq!(latest.0["arguments"]["breakpoints"], json!([{"line":9}]));
    assert_eq!(app.editor.breakpoints[&path][0].id, None);
    reply(
        &latest.1,
        &latest.0,
        json!({"breakpoints":[{"id":2,"verified":true,"message":"bound","line":11,"column":3}]}),
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while app.editor.breakpoints[&path][0].id != Some(2) {
            let event = app.editor.wait_event().await;
            app.handle_editor_event(event).await;
        }
    })
    .await?;
    let point = &app.editor.breakpoints[&path][0];
    assert!(point.verified);
    assert_eq!(
        (point.line, point.column, point.message.as_deref()),
        (10, Some(3), Some("bound"))
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(30), requests.recv())
            .await
            .is_err()
    );
    reply(
        &other.1,
        &other.0,
        json!({"breakpoints":[{"verified":true}]}),
    )
    .await?;
    let done = next_request(&mut app, &mut requests).await?;
    assert_eq!(done.0["command"], "configurationDone");
    reply(&done.1, &done.0, json!({})).await?;
    adapter.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_breakpoint_configuration_finishes_immediately() -> anyhow::Result<()> {
    let (mut app, id, mut requests, adapter) = test_adapter().await?;
    assert!(
        app.editor
            .handle_debugger_message(id, event("initialized", Value::Null))
            .await
    );
    let done = next_request(&mut app, &mut requests).await?;
    assert_eq!(done.0["command"], "configurationDone");
    reply(&done.1, &done.0, json!({})).await?;
    adapter.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn prepared_start_publishes_the_client_and_launches_with_the_requested_arguments(
) -> anyhow::Result<()> {
    let (address, mut requests, adapter) = listening_adapter().await?;
    let mut app = AppBuilder::new().build()?;
    let args = json!({"program": "example"});
    let id = app.editor.start_debug_adapter(
        Some(address),
        adapter_config(),
        helix_dap::ConnectionType::Launch,
        args.clone(),
    );
    assert!(app.editor.debug_adapters.get_client(id).is_none());
    let (launch, writer) = next_request(&mut app, &mut requests).await?;
    assert_eq!(launch["command"], "launch");
    assert_eq!(launch["arguments"], args);
    assert_eq!(
        app.editor.debug_adapters.get_active_client().unwrap().id(),
        id
    );
    reply(&writer, &launch, json!({})).await?;
    adapter.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn reverse_start_debugging_replies_after_child_attach_without_stalling_parent(
) -> anyhow::Result<()> {
    let (mut app, parent, mut parent_requests, parent_adapter) = test_adapter().await?;
    let child = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    app.editor
        .debug_adapters
        .get_client_mut(parent)
        .unwrap()
        .socket = Some(child.local_addr()?);
    let request = serde_json::from_value(json!({
        "type":"request", "seq":42, "command":"startDebugging",
        "arguments":{"request":"attach","configuration":{"processId":12}}
    }))?;
    tokio::time::timeout(
        Duration::from_secs(2),
        app.editor.handle_debugger_message(parent, request),
    )
    .await?;
    // The handler returned before the child accepted, let alone replied to initialize.
    let (stream, _) = tokio::time::timeout(Duration::from_secs(2), child.accept()).await??;
    let (reader, writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let writer = Arc::new(Mutex::new(writer));
    let initialize =
        tokio::time::timeout(Duration::from_secs(2), read_request(&mut reader)).await??;
    assert_eq!(initialize["command"], "initialize");
    reply(&writer, &initialize, json!({})).await?;
    let attach = tokio::time::timeout(Duration::from_secs(2), async {
        let request = read_request(&mut reader);
        tokio::pin!(request);
        loop {
            tokio::select! {
                request = &mut request => break request,
                event = app.editor.wait_event() => { app.handle_editor_event(event).await; }
            }
        }
    })
    .await??;
    assert_eq!(attach["command"], "attach");
    assert_eq!(attach["arguments"]["processId"], 12);
    assert!(matches!(
        parent_requests.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    reply(&writer, &attach, json!({})).await?;
    let (response, _) = next_request(&mut app, &mut parent_requests).await?;
    assert_eq!(response["request_seq"], 42);
    assert_eq!(response["success"], true);
    assert_eq!(
        app.editor.debug_adapters.get_active_client().unwrap().id(),
        parent
    );
    parent_adapter.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_after_handshake_discards_the_prepared_client() -> anyhow::Result<()> {
    let (address, _requests, adapter) = listening_adapter().await?;
    let mut registry = helix_dap::registry::Registry::new();
    let (id, start) = registry.reserve_start(Some(address), adapter_config(), false);
    let started = tokio::time::timeout(Duration::from_secs(2), start)
        .await?
        .unwrap()?;
    assert!(registry.cancel_startup());
    assert!(registry.finish_start(id, Ok(started)).is_none());
    assert!(registry.get_client(id).is_none());
    // The fixture was blocked reading the next frame when the client was dropped.
    assert!(tokio::time::timeout(Duration::from_secs(2), adapter)
        .await??
        .is_err());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cancellation_during_initialize_releases_connection_without_publishing(
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut app = AppBuilder::new().build()?;
    let id = app.editor.start_debug_adapter(
        Some(listener.local_addr()?),
        adapter_config(),
        helix_dap::ConnectionType::Launch,
        json!({}),
    );
    let (stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept()).await??;
    let mut reader = BufReader::new(stream);
    let request = tokio::time::timeout(Duration::from_secs(2), read_request(&mut reader)).await??;
    assert_eq!(request["command"], "initialize");
    assert!(app.editor.debug_adapters.get_client(id).is_none());
    assert!(app.editor.debug_adapters.cancel_startup());
    let mut byte = [0];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), reader.read(&mut byte)).await??,
        0
    );
    assert!(app.editor.debug_adapters.get_active_client().is_none());
    Ok(())
}

// The test executable doubles as a portable TCP adapter process. Libtest's
// skip filters carry fixture arguments without a shell or external interpreter.
#[test]
fn tcp_adapter_subprocess() {
    let Some(port) =
        std::env::args().find_map(|arg| arg.strip_prefix("dap-fixture-port-")?.parse::<u16>().ok())
    else {
        return;
    };
    if std::env::args().any(|arg| arg == "dap-delay-listen") {
        std::thread::sleep(Duration::from_millis(650));
    }
    let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let (mut stream, _) = listener.accept().unwrap();
    // Stay alive until the client releases its connection.
    let mut byte = [0];
    let _ = std::io::Read::read(&mut stream, &mut byte);
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_startup_probes_immediate_and_delayed_listeners_and_detects_exit() -> anyhow::Result<()>
{
    let binary = std::env::current_exe()?;
    let binary = binary.to_str().unwrap();
    for delayed in [false, true] {
        let mut args = vec!["--exact", "test::dap_background::tcp_adapter_subprocess"];
        if delayed {
            args.extend(["--skip", "dap-delay-listen"]);
        }
        let (client, _) = helix_dap::Client::tcp_process(
            binary,
            args,
            "--skip dap-fixture-port-{}",
            Default::default(),
        )
        .await?;
        assert!(client.socket.is_some());
    }
    let result = helix_dap::Client::tcp_process(
        binary,
        vec!["--list"],
        "--skip dap-fixture-port-{}",
        Default::default(),
    )
    .await;
    assert!(matches!(result, Err(err) if err.to_string().contains("exited before accepting")));
    Ok(())
}
