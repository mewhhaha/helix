use crate::editor::{Action, Breakpoint, TerminalConfig};
use crate::{align_view, Align, Editor};
use anyhow::bail;
use dap::requests::DisconnectArguments;
use dap::requests::ThreadsArguments;
use helix_core::{syntax::config::DebugAdapterConfig, Selection};
use helix_dap::{
    self as dap, registry::DebugAdapterId, ConnectionType, Payload, Request, ThreadId,
};
use log::warn;
use serde_json::{json, Value};
use std::fmt::Write;
use std::path::PathBuf;

#[macro_export]
macro_rules! debugger {
    ($editor:expr) => {{
        let Some(debugger) = $editor.debug_adapters.get_active_client_mut() else {
            return;
        };
        debugger
    }};
}

// general utils:
pub fn dap_pos_to_pos(doc: &helix_core::Rope, line: usize, column: usize) -> Option<usize> {
    // 1-indexing to 0 indexing
    let line = doc.try_line_to_char(line - 1).ok()?;
    let pos = line + column.saturating_sub(1);
    // TODO: this is probably utf-16 offsets
    Some(pos)
}

pub fn select_thread_id(editor: &mut Editor, thread_id: ThreadId, force: bool) {
    let debugger = debugger!(editor);
    if !force && debugger.thread_id.is_some() {
        return;
    }
    let id = debugger.id();
    debugger.select_thread(thread_id);
    if let Some(frame) = debugger
        .stack_frames
        .get(&thread_id)
        .and_then(|frames| frames.first())
        .cloned()
    {
        debugger.select_frame(0);
        jump_to_stack_frame(editor, &frame);
    } else {
        editor.request_stack_trace(id, thread_id);
    }
}

pub(crate) struct ParentRequest {
    id: DebugAdapterId,
    seq: u64,
    guard: dap::RequestGuard,
}

impl ParentRequest {
    fn reply(self, editor: &Editor, result: dap::Result<Value>) {
        if self.guard.is_current() {
            if let Some(client) = editor.debug_adapters.get_client(self.id) {
                tokio::spawn(client.reply(self.seq, "startDebugging", result));
            }
        }
    }
}

pub(crate) enum PreparedDap {
    Started {
        id: DebugAdapterId,
        result: dap::Result<dap::registry::StartedClient>,
        request: ConnectionType,
        args: Value,
        parent: Option<ParentRequest>,
    },
    Launched {
        id: DebugAdapterId,
        guard: dap::RequestGuard,
        result: dap::Result<Value>,
        parent: Option<ParentRequest>,
    },
    Breakpoints {
        id: DebugAdapterId,
        path: PathBuf,
        revision: u64,
        guard: dap::RequestGuard,
        requested: Vec<dap::SourceBreakpoint>,
        response: dap::Result<Option<Vec<dap::Breakpoint>>>,
    },
    Configured {
        id: DebugAdapterId,
        guard: dap::RequestGuard,
        result: dap::Result<()>,
    },
    Stack {
        id: DebugAdapterId,
        thread: ThreadId,
        request: u64,
        guard: dap::RequestGuard,
        frames: dap::Result<dap::requests::StackTraceResponse>,
    },
    Threads {
        id: DebugAdapterId,
        guard: dap::RequestGuard,
        reason: String,
        threads: dap::Result<dap::requests::ThreadsResponse>,
    },
}

pub fn jump_to_stack_frame(editor: &mut Editor, frame: &helix_dap::StackFrame) {
    let path = if let Some(helix_dap::Source {
        path: Some(ref path),
        ..
    }) = frame.source
    {
        path.clone()
    } else {
        return;
    };

    if let Err(e) = editor.open(&path, Action::Replace) {
        editor.set_error(format!("Unable to jump to stack frame: {}", e));
        return;
    }

    let (view, doc) = current!(editor);

    let text_end = doc.text().len_chars().saturating_sub(1);
    let start = dap_pos_to_pos(doc.text(), frame.line, frame.column).unwrap_or(0);
    let end = frame
        .end_line
        .and_then(|end_line| dap_pos_to_pos(doc.text(), end_line, frame.end_column.unwrap_or(0)))
        .unwrap_or(start);

    let selection = Selection::single(start.min(text_end), end.min(text_end));
    doc.set_selection(view.id, selection);
    align_view(doc, view, Align::Center);
}

fn validate_breakpoints(debugger: &dap::Client, breakpoints: &[Breakpoint]) -> anyhow::Result<()> {
    if let Some(caps) = debugger.caps.as_ref() {
        if breakpoints.iter().any(|b| b.condition.is_some())
            && !caps.supports_conditional_breakpoints.unwrap_or_default()
        {
            bail!("Can't edit breakpoint: debugger does not support conditional breakpoints")
        }
        if breakpoints.iter().any(|b| b.hit_condition.is_some())
            && !caps
                .supports_hit_conditional_breakpoints
                .unwrap_or_default()
        {
            bail!("Can't edit breakpoint: debugger does not support hit conditional breakpoints")
        }
        if breakpoints.iter().any(|b| b.log_message.is_some())
            && !caps.supports_log_points.unwrap_or_default()
        {
            bail!("Can't edit breakpoint: debugger does not support logpoints")
        }
    }
    Ok(())
}

fn source_breakpoint(breakpoint: &Breakpoint) -> dap::SourceBreakpoint {
    dap::SourceBreakpoint {
        line: breakpoint.line + 1,
        column: breakpoint.column,
        condition: breakpoint.condition.clone(),
        hit_condition: breakpoint.hit_condition.clone(),
        log_message: breakpoint.log_message.clone(),
    }
}

fn run_in_terminal(
    terminal: Option<&TerminalConfig>,
    arguments: &dap::requests::RunInTerminalArguments,
) -> dap::Result<dap::requests::RunInTerminalResponse> {
    let terminal = terminal
        .ok_or_else(|| dap::Error::Other(anyhow::anyhow!("No external terminal defined")))?;
    let process = std::process::Command::new(&terminal.command)
        .args(&terminal.args)
        .args(&arguments.args)
        .spawn()
        .map_err(|err| {
            dap::Error::Other(anyhow::anyhow!("Error starting external terminal: {err}"))
        })?;

    Ok(dap::requests::RunInTerminalResponse {
        process_id: Some(process.id()),
        shell_process_id: None,
    })
}

impl Editor {
    pub fn start_debug_adapter(
        &mut self,
        socket: Option<std::net::SocketAddr>,
        config: DebugAdapterConfig,
        request: ConnectionType,
        args: Value,
    ) -> DebugAdapterId {
        self.debug_adapters.cancel_startup();
        self.set_status("Starting debug adapter...");
        self.prepare_debug_adapter(socket, config, request, args, None)
    }

    fn prepare_debug_adapter(
        &mut self,
        socket: Option<std::net::SocketAddr>,
        config: DebugAdapterConfig,
        request: ConnectionType,
        args: Value,
        parent: Option<ParentRequest>,
    ) -> DebugAdapterId {
        let supports_terminal = self.config().terminal.is_some();
        let (id, start) = self
            .debug_adapters
            .reserve_start(socket, config, supports_terminal);
        self.dap_tasks.push(tokio::spawn(async move {
            let result = if let Some(parent) = &parent {
                tokio::select! {
                    biased;
                    _ = parent.guard.canceled() => None,
                    result = start => result,
                }
            } else {
                start.await
            };
            Some(PreparedDap::Started {
                id,
                result: result.unwrap_or(Err(dap::Error::StreamClosed)),
                request,
                args,
                parent,
            })
        }));
        id
    }

    fn start_child_debug_adapter(
        &mut self,
        id: DebugAdapterId,
        seq: u64,
        arguments: dap::requests::StartDebuggingArguments,
    ) -> dap::Result<()> {
        let parent = self
            .debug_adapters
            .get_client(id)
            .ok_or(dap::Error::StreamClosed)?;
        let socket = parent
            .socket
            .ok_or_else(|| anyhow::anyhow!("Child debugger requires a TCP parent"))?;
        let config = parent
            .config
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Parent debugger has no configuration"))?;
        let guard = parent.session_guard();
        self.prepare_debug_adapter(
            Some(socket),
            config,
            arguments.request,
            arguments.configuration,
            Some(ParentRequest { id, seq, guard }),
        );
        Ok(())
    }

    fn launch_debug_adapter(
        &mut self,
        id: DebugAdapterId,
        request: ConnectionType,
        args: Value,
        parent: Option<ParentRequest>,
    ) {
        use futures_util::future::Either;
        let client = self
            .debug_adapters
            .get_client_mut(id)
            .expect("newly registered adapter");
        let call = match request {
            ConnectionType::Launch => Either::Left(client.launch(args)),
            ConnectionType::Attach => Either::Right(client.attach(args)),
        };
        let guard = client.session_guard();
        self.dap_tasks.push(tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = guard.canceled() => Err(dap::Error::StreamClosed),
                result = call => result,
            };
            Some(PreparedDap::Launched {
                id,
                guard,
                result,
                parent,
            })
        }));
    }

    pub fn sync_breakpoints(&mut self, id: DebugAdapterId, path: PathBuf) -> anyhow::Result<()> {
        let Some(debugger) = self.debug_adapters.get_client_mut(id) else {
            return Ok(());
        };
        let breakpoints = self
            .breakpoints
            .get(&path)
            .map(Vec::as_slice)
            .unwrap_or_default();
        validate_breakpoints(debugger, breakpoints)?;
        let requested = breakpoints.iter().map(source_breakpoint).collect();
        if let Some((revision, requested)) = debugger.queue_breakpoints(path.clone(), requested) {
            self.send_breakpoints(id, path, revision, requested);
        }
        Ok(())
    }

    fn send_breakpoints(
        &mut self,
        id: DebugAdapterId,
        path: PathBuf,
        revision: u64,
        requested: Vec<dap::SourceBreakpoint>,
    ) {
        let debugger = self
            .debug_adapters
            .get_client(id)
            .expect("breakpoint sync has a live adapter");
        let guard = debugger.session_guard();
        let request = debugger.set_breakpoints(path.clone(), requested.clone());
        self.dap_tasks.push(tokio::spawn(async move {
            let response = tokio::select! {
                biased;
                _ = guard.canceled() => return None,
                result = request => result,
            };
            Some(PreparedDap::Breakpoints {
                id,
                path,
                revision,
                guard,
                requested,
                response,
            })
        }));
    }

    fn finish_breakpoint_configuration(&mut self, id: DebugAdapterId) {
        let Some(debugger) = self.debug_adapters.get_client_mut(id) else {
            return;
        };
        if !debugger.take_ready_configuration() {
            return;
        }
        let guard = debugger.session_guard();
        let request = debugger.configuration_done();
        self.dap_tasks.push(tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = guard.canceled() => return None,
                result = request => result,
            };
            Some(PreparedDap::Configured { id, guard, result })
        }));
    }

    fn request_stack_trace(&mut self, id: DebugAdapterId, thread: ThreadId) {
        let Some(debugger) = self.debug_adapters.get_client_mut(id) else {
            return;
        };
        let Some((requester, guard, request)) = debugger.begin_stack_trace(thread) else {
            return;
        };
        self.dap_tasks.push(tokio::spawn(async move {
            let frames = requester.stack_trace(thread, &guard).await?;
            Some(PreparedDap::Stack {
                id,
                thread,
                request,
                guard,
                frames,
            })
        }));
    }

    pub(crate) fn apply_prepared_dap(&mut self, prepared: PreparedDap) -> bool {
        match prepared {
            PreparedDap::Started {
                id,
                result,
                request,
                args,
                parent,
            } => {
                if parent.as_ref().is_some_and(|p| !p.guard.is_current()) {
                    self.debug_adapters.remove_client(id);
                    return false;
                }
                match self.debug_adapters.finish_start(id, result) {
                    None => {
                        if let Some(parent) = parent {
                            parent.reply(self, Err(dap::Error::StreamClosed));
                        }
                        return false;
                    }
                    Some(Err(err)) => {
                        self.set_error(format!("Failed to start debug adapter: {err}"));
                        if let Some(parent) = parent {
                            parent.reply(self, Err(err));
                        }
                    }
                    Some(Ok(id)) => {
                        if parent.is_none() {
                            self.debug_adapters.set_active_client(id);
                        }
                        self.launch_debug_adapter(id, request, args, parent);
                    }
                }
            }
            PreparedDap::Launched {
                id,
                guard,
                result,
                parent,
            } => {
                let current = guard.is_current();
                let result = if current {
                    result
                } else {
                    Err(dap::Error::StreamClosed)
                };
                if current {
                    if let Err(err) = &result {
                        self.set_error(format!("Failed to start debugging session: {err}"));
                        if self
                            .debug_adapters
                            .get_active_client()
                            .is_some_and(|active| active.id() == id)
                        {
                            self.debug_adapters.unset_active_client();
                        }
                        self.debug_adapters.remove_client(id);
                    }
                }
                if let Some(parent) = parent {
                    parent.reply(self, result.map(|_| json!({"success": true})));
                }
                return current;
            }
            PreparedDap::Breakpoints {
                id,
                path,
                revision,
                guard,
                requested,
                response,
            } => {
                if !guard.is_current() {
                    return false;
                }
                let Some(debugger) = self.debug_adapters.get_client_mut(id) else {
                    return false;
                };
                if let Some((next_revision, next)) =
                    debugger.finish_breakpoint_sync(&path, revision)
                {
                    self.send_breakpoints(id, path, next_revision, next);
                } else if self
                    .debug_adapters
                    .get_active_client()
                    .is_some_and(|active| active.id() == id)
                {
                    match response {
                        Ok(Some(ack)) => {
                            if let Some(points) = self.breakpoints.get_mut(&path) {
                                // Adapter events or edits in another session can also change the list.
                                if points.iter().map(source_breakpoint).eq(requested) {
                                    for (point, ack) in points.iter_mut().zip(ack) {
                                        point.id = ack.id;
                                        point.verified = ack.verified;
                                        point.message = ack.message;
                                        if let Some(line) = ack.line {
                                            point.line = line.saturating_sub(1);
                                        }
                                        point.column = ack.column;
                                    }
                                }
                            }
                        }
                        Ok(None) => (),
                        Err(err) => self.set_error(format!("Failed to set breakpoints: {err}")),
                    }
                }
                self.finish_breakpoint_configuration(id);
            }
            PreparedDap::Configured { id, guard, result } => {
                if !guard.is_current()
                    || self
                        .debug_adapters
                        .get_active_client()
                        .is_none_or(|active| active.id() != id)
                {
                    return false;
                }
                match result {
                    Ok(()) => self.set_status("Debugged application started"),
                    Err(err) => self.set_error(format!("Debugger configuration failed: {err}")),
                }
            }
            PreparedDap::Stack {
                id,
                thread,
                request,
                guard,
                frames,
            } => {
                if !guard.is_current() {
                    return false;
                }
                let active = self
                    .debug_adapters
                    .get_active_client()
                    .is_some_and(|client| client.id() == id);
                let Some(debugger) = self.debug_adapters.get_client_mut(id) else {
                    return false;
                };
                if !debugger.finish_stack_trace(thread, request) {
                    return false;
                }
                let frames = match frames {
                    Ok(response) => response.stack_frames,
                    Err(err) => {
                        self.set_error(format!("Failed to get stack frames: {err}"));
                        return true;
                    }
                };
                let selected =
                    debugger.thread_id == Some(thread) && debugger.active_frame.is_none();
                let frame = selected.then(|| frames.first().cloned()).flatten();
                debugger.stack_frames.insert(thread, frames);
                if selected {
                    debugger.select_frame(0);
                }
                if let Some(frame) = frame.filter(|_| active) {
                    jump_to_stack_frame(self, &frame);
                }
            }
            PreparedDap::Threads {
                id,
                guard,
                reason,
                threads,
            } => {
                if !guard.is_current() {
                    return false;
                }
                let active = self
                    .debug_adapters
                    .get_active_client()
                    .is_some_and(|client| client.id() == id);
                let Some(debugger) = self.debug_adapters.get_client_mut(id) else {
                    return false;
                };
                let threads = match threads {
                    Ok(response) => response.threads,
                    Err(err) => {
                        self.set_error(format!("Failed to get threads: {err}"));
                        return true;
                    }
                };
                for thread in &threads {
                    debugger.thread_states.insert(thread.id, reason.clone());
                }
                if active && debugger.thread_id.is_none() {
                    if let Some(thread) = threads.first() {
                        select_thread_id(self, thread.id, false);
                    }
                }
            }
        }
        true
    }

    pub async fn handle_debugger_message(
        &mut self,
        id: DebugAdapterId,
        payload: helix_dap::Payload,
    ) -> bool {
        use helix_dap::{events, Event};

        match payload {
            Payload::Event(event) => {
                let event = match Event::parse(&event.event, event.body) {
                    Ok(event) => event,
                    Err(dap::Error::Unhandled) => {
                        log::info!("Discarding unknown DAP event '{}'", event.event);
                        return false;
                    }
                    Err(err) => {
                        log::warn!("Discarding invalid DAP event '{}': {err}", event.event);
                        return false;
                    }
                };
                match event {
                    Event::Stopped(events::StoppedBody {
                        thread_id,
                        description,
                        text,
                        reason,
                        all_threads_stopped,
                        ..
                    }) => {
                        let debugger = match self.debug_adapters.get_client_mut(id) {
                            Some(debugger) => debugger,
                            None => return false,
                        };

                        let all_threads_stopped = all_threads_stopped.unwrap_or_default();

                        let selected = if debugger.is_resuming() {
                            thread_id.or(debugger.thread_id)
                        } else {
                            debugger.thread_id.or(thread_id)
                        };
                        debugger.begin_stop();
                        if let Some(thread) = thread_id {
                            debugger.thread_states.insert(thread, reason.clone());
                        }
                        if let Some(thread) = selected {
                            debugger.select_thread(thread);
                        }
                        // Fetch the selected stack first; other stacks are loaded on demand
                        // when switching threads rather than delaying the stop event.
                        let threads_request = all_threads_stopped
                            .then(|| (debugger.requester(), debugger.stop_guard()));
                        if let Some(thread) = selected {
                            self.request_stack_trace(id, thread);
                        }
                        if let Some((requester, guard)) = threads_request {
                            let reason = reason.clone();
                            self.dap_tasks.push(tokio::spawn(async move {
                                let threads = tokio::select! {
                                    biased;
                                    _ = guard.canceled() => return None,
                                    result = requester.request::<dap::requests::Threads>(Some(ThreadsArguments {})) => result,
                                };
                                Some(PreparedDap::Threads { id, guard, reason, threads })
                            }));
                        }

                        let scope = match thread_id {
                            Some(id) => format!("Thread {}", id),
                            None => "Target".to_owned(),
                        };

                        let mut status = format!("{} stopped because of {}", scope, reason);
                        if let Some(desc) = description {
                            write!(status, " {}", desc).unwrap();
                        }
                        if let Some(text) = text {
                            write!(status, " {}", text).unwrap();
                        }
                        if all_threads_stopped {
                            status.push_str(" (all threads stopped)");
                        }

                        self.set_status(status);
                    }
                    Event::Continued(events::ContinuedBody {
                        thread_id,
                        all_threads_continued,
                    }) => {
                        let debugger = match self.debug_adapters.get_client_mut(id) {
                            Some(debugger) => debugger,
                            None => return false,
                        };

                        debugger
                            .thread_states
                            .insert(thread_id, "running".to_owned());
                        debugger.invalidate_thread_stack(thread_id);
                        if all_threads_continued.unwrap_or(true)
                            || debugger.thread_id == Some(thread_id)
                        {
                            debugger.resume_application();
                        }
                    }
                    Event::Thread(thread) => {
                        self.set_status(format!("Thread {}: {}", thread.thread_id, thread.reason));
                        let debugger = match self.debug_adapters.get_client_mut(id) {
                            Some(debugger) => debugger,
                            None => return false,
                        };

                        if thread.reason == "exited" {
                            debugger.invalidate_thread_stack(thread.thread_id);
                            if debugger.thread_id == Some(thread.thread_id) {
                                debugger.resume_application();
                            }
                        }
                    }
                    Event::Breakpoint(events::BreakpointBody { reason, breakpoint }) => {
                        match &reason[..] {
                            "new" => {
                                if let Some(source) = breakpoint.source {
                                    let Some(path) = source.path else {
                                        warn!("DAP breakpoint event missing source path");
                                        return false;
                                    };
                                    let Some(line) = breakpoint.line else {
                                        warn!("DAP breakpoint event missing line");
                                        return false;
                                    };
                                    self.breakpoints.entry(path).or_default().push(Breakpoint {
                                        id: breakpoint.id,
                                        verified: breakpoint.verified,
                                        message: breakpoint.message.clone(),
                                        line: line.saturating_sub(1),
                                        column: breakpoint.column,
                                        ..Default::default()
                                    });
                                    if let Some(message) = &breakpoint.message {
                                        self.set_status(format!("Breakpoint: {}", message));
                                    }
                                }
                            }
                            "changed" => {
                                let Some(id) = breakpoint.id else {
                                    warn!("DAP breakpoint event missing id");
                                    return false;
                                };
                                if let Some(source) = &breakpoint.source {
                                    if source.path.is_none() {
                                        warn!("DAP breakpoint event missing source path");
                                    }
                                }
                                if breakpoint.line.is_none() {
                                    warn!("DAP breakpoint event missing line");
                                }
                                for breakpoints in self.breakpoints.values_mut() {
                                    if let Some(i) =
                                        breakpoints.iter().position(|b| b.id == Some(id))
                                    {
                                        breakpoints[i].verified = breakpoint.verified;
                                        breakpoints[i].message = breakpoint
                                            .message
                                            .clone()
                                            .or_else(|| breakpoints[i].message.take());
                                        breakpoints[i].line =
                                            breakpoint.line.map_or(breakpoints[i].line, |line| {
                                                line.saturating_sub(1)
                                            });
                                        breakpoints[i].column =
                                            breakpoint.column.or(breakpoints[i].column);
                                    }
                                }
                                if let Some(message) = &breakpoint.message {
                                    self.set_status(format!("Breakpoint: {}", message));
                                }
                            }
                            "removed" => {
                                let Some(id) = breakpoint.id else {
                                    warn!("DAP breakpoint event missing id");
                                    return false;
                                };
                                for breakpoints in self.breakpoints.values_mut() {
                                    if let Some(i) =
                                        breakpoints.iter().position(|b| b.id == Some(id))
                                    {
                                        breakpoints.remove(i);
                                    }
                                }
                            }
                            reason => {
                                warn!("Unknown breakpoint event: {}", reason);
                            }
                        }
                    }
                    Event::Output(events::OutputBody {
                        category, output, ..
                    }) => {
                        let prefix = match category {
                            Some(category) => {
                                if &category == "telemetry" {
                                    return false;
                                }
                                format!("Debug ({}):", category)
                            }
                            None => "Debug:".to_owned(),
                        };

                        log::info!("{}", output);
                        self.set_status(format!("{} {}", prefix, output));
                    }
                    Event::ProgressStart(body) => {
                        let status = {
                            let debugger = match self.debug_adapters.get_client_mut(id) {
                                Some(debugger) => debugger,
                                None => return false,
                            };

                            debugger.progress_start(body)
                        };

                        self.set_status(status);
                    }
                    Event::ProgressUpdate(body) => {
                        let status = {
                            let debugger = match self.debug_adapters.get_client_mut(id) {
                                Some(debugger) => debugger,
                                None => return false,
                            };

                            debugger.progress_update(body)
                        };

                        if let Some(status) = status {
                            self.set_status(status);
                        }
                    }
                    Event::ProgressEnd(body) => {
                        let status = {
                            let debugger = match self.debug_adapters.get_client_mut(id) {
                                Some(debugger) => debugger,
                                None => return false,
                            };

                            debugger.progress_end(body)
                        };

                        if let Some(status) = status {
                            self.set_status(status);
                        }
                    }
                    Event::Initialized(_) => {
                        self.set_status("Debugger initialized...");
                        let debugger = match self.debug_adapters.get_client_mut(id) {
                            Some(debugger) => debugger,
                            None => return false,
                        };

                        debugger.begin_breakpoint_configuration();
                        let paths: Vec<_> = self
                            .breakpoints
                            .iter()
                            .filter(|(_, points)| !points.is_empty())
                            .map(|(path, _)| path.clone())
                            .collect();
                        for path in paths {
                            if let Err(err) = self.sync_breakpoints(id, path) {
                                self.set_error(err.to_string());
                            }
                        }
                        self.finish_breakpoint_configuration(id);
                        self.debug_adapters.set_active_client(id);
                    }
                    Event::Terminated(terminated) => {
                        let debugger = match self.debug_adapters.get_client_mut(id) {
                            Some(debugger) => debugger,
                            None => return false,
                        };

                        let restart_arg = if let Some(terminated) = terminated {
                            terminated.restart
                        } else {
                            None
                        };

                        let restart_bool = restart_arg
                            .as_ref()
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let disconnect_args = Some(DisconnectArguments {
                            restart: Some(restart_bool),
                            terminate_debuggee: None,
                            suspend_debuggee: None,
                        });

                        if let Err(err) = debugger.disconnect(disconnect_args).await {
                            self.set_error(format!(
                                "Cannot disconnect debugger upon terminated event receival {:?}",
                                err
                            ));
                            return false;
                        }

                        match restart_arg {
                            Some(Value::Bool(false)) | None => {
                                self.debug_adapters.remove_client(id);
                                self.debug_adapters.unset_active_client();
                                self.set_status(
                                    "Terminated debugging session and disconnected debugger.",
                                );

                                // Go through all breakpoints and set verfified to false
                                // this should update the UI to show the breakpoints are no longer connected
                                for breakpoints in self.breakpoints.values_mut() {
                                    for breakpoint in breakpoints.iter_mut() {
                                        breakpoint.verified = false;
                                    }
                                }
                            }
                            Some(val) => {
                                log::info!("Attempting to restart debug session.");
                                let connection_type = match debugger.connection_type() {
                                    Some(connection_type) => connection_type,
                                    None => {
                                        self.set_error("No starting request found, to be used in restarting the debugging session.");
                                        return false;
                                    }
                                };

                                let relaunch_resp = if let ConnectionType::Launch = connection_type
                                {
                                    debugger.launch(val).await
                                } else {
                                    debugger.attach(val).await
                                };

                                if let Err(err) = relaunch_resp {
                                    self.set_error(format!(
                                        "Failed to restart debugging session: {:?}",
                                        err
                                    ));
                                }
                            }
                        }
                    }
                    Event::Exited(resp) => {
                        if let Some(debugger) = self.debug_adapters.get_client_mut(id) {
                            debugger.resume_application();
                        }
                        let exit_code = resp.exit_code;
                        if exit_code != 0 {
                            self.set_error(format!(
                                "Debuggee failed to exit successfully (exit code: {exit_code})."
                            ));
                        }
                    }
                    ev => {
                        log::warn!("Unhandled event {:?}", ev);
                        return false; // return early to skip render
                    }
                }
            }
            Payload::Response(_) => unreachable!(),
            Payload::Request(request) => {
                let reply = match Request::parse(&request.command, request.arguments) {
                    Ok(Request::RunInTerminal(arguments)) => {
                        let reply = run_in_terminal(self.config().terminal.as_ref(), &arguments);
                        if let Err(err) = &reply {
                            self.set_error(err.to_string());
                        }
                        reply.map(|response| json!(response))
                    }
                    Ok(Request::StartDebugging(arguments)) => {
                        match self.start_child_debug_adapter(id, request.seq, arguments) {
                            // Reply after the child has initialized and launched. The parent
                            // and child can both send events while this request is pending.
                            Ok(()) => return true,
                            Err(err) => {
                                self.set_error(format!("Failed to create child debugger: {err}"));
                                Err(err)
                            }
                        }
                    }
                    Err(err) => Err(err),
                };

                if let Some(debugger) = self.debug_adapters.get_client_mut(id) {
                    debugger
                        .reply(request.seq, &request.command, reply)
                        .await
                        .ok();
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal_arguments() -> dap::requests::RunInTerminalArguments {
        dap::requests::RunInTerminalArguments {
            kind: Some("external".into()),
            title: None,
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            args: vec!["debuggee".into()],
            env: None,
        }
    }

    #[test]
    fn missing_terminal_returns_an_error_for_the_adapter() {
        let result = run_in_terminal(None, &terminal_arguments());

        assert_eq!(
            result.unwrap_err().to_string(),
            "No external terminal defined"
        );
    }

    #[test]
    fn terminal_spawn_failure_returns_an_error_for_the_adapter() {
        let directory = tempfile::tempdir().unwrap();
        let terminal = TerminalConfig {
            command: directory
                .path()
                .join("missing-terminal")
                .to_string_lossy()
                .into_owned(),
            args: Vec::new(),
        };
        let result = run_in_terminal(Some(&terminal), &terminal_arguments());

        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("Error starting external terminal:"));
    }
}
