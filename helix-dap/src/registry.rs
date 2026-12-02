use crate::{Client, Payload, Result, StackFrame};
use futures_util::stream::SelectAll;
use helix_core::syntax::config::DebugAdapterConfig;
use slotmap::SlotMap;
use std::fmt;
use std::future::Future;
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};
use tokio_stream::wrappers::UnboundedReceiverStream;

pub struct StartedClient {
    client: Box<Client>,
    incoming: UnboundedReceiver<(DebugAdapterId, Payload)>,
}

enum Entry {
    Starting(oneshot::Sender<()>),
    Ready(Box<Client>),
}

/// Manages reserved adapter IDs, initialized clients and their event streams.
pub struct Registry {
    inner: SlotMap<DebugAdapterId, Entry>,
    /// The active debugger client
    ///
    /// TODO: You can have multiple active debuggers, so the concept of a single active debugger
    /// may need to be changed
    current_client_id: Option<DebugAdapterId>,
    /// A stream of incoming messages from all debuggers
    pub incoming: SelectAll<UnboundedReceiverStream<(DebugAdapterId, Payload)>>,
}

impl Registry {
    /// Creates a new DebuggerService instance
    pub fn new() -> Self {
        Self {
            inner: SlotMap::with_key(),
            current_client_id: None,
            incoming: SelectAll::new(),
        }
    }

    pub fn reserve_start(
        &mut self,
        socket: Option<std::net::SocketAddr>,
        config: DebugAdapterConfig,
        supports_run_in_terminal: bool,
    ) -> (
        DebugAdapterId,
        impl Future<Output = Option<Result<StartedClient>>> + Send + 'static,
    ) {
        let (cancel, canceled) = oneshot::channel();
        let id = self.inner.insert(Entry::Starting(cancel));
        let start = async move {
            let (mut client, incoming) = match socket {
                Some(socket) => Client::tcp(socket, id).await?,
                None => {
                    let args: Vec<_> = config.args.iter().map(String::as_str).collect();
                    Client::process(
                        &config.transport,
                        &config.command,
                        args,
                        config.port_arg.as_deref(),
                        id,
                    )
                    .await?
                }
            };
            client
                .initialize(config.name.clone(), supports_run_in_terminal)
                .await?;
            client.quirks = config.quirks.clone();
            client.config = Some(config);
            Ok(StartedClient {
                client: Box::new(client),
                incoming,
            })
        };
        (id, async move {
            tokio::select! {
                biased;
                _ = canceled => None,
                result = start => Some(result),
            }
        })
    }

    pub fn finish_start(
        &mut self,
        id: DebugAdapterId,
        started: Result<StartedClient>,
    ) -> Option<Result<DebugAdapterId>> {
        let slot = self.inner.get_mut(id)?;
        if !matches!(slot, Entry::Starting(_)) {
            return None;
        }
        Some(match started {
            Ok(StartedClient {
                mut client,
                incoming,
            }) => {
                client.finish_startup();
                *slot = Entry::Ready(client);
                self.incoming.push(UnboundedReceiverStream::new(incoming));
                Ok(id)
            }
            Err(err) => {
                self.inner.remove(id);
                Err(err)
            }
        })
    }

    pub async fn start_client(
        &mut self,
        socket: Option<std::net::SocketAddr>,
        config: &DebugAdapterConfig,
        supports_run_in_terminal: bool,
    ) -> Result<DebugAdapterId> {
        let (id, start) = self.reserve_start(socket, config.clone(), supports_run_in_terminal);
        // A caller can drop this future while it owns the registry borrow.
        // Release the reserved ID in that case as well as on initialization failure.
        struct Reservation<'a> {
            registry: &'a mut Registry,
            id: DebugAdapterId,
        }
        impl Drop for Reservation<'_> {
            fn drop(&mut self) {
                if matches!(self.registry.inner.get(self.id), Some(Entry::Starting(_))) {
                    self.registry.remove_client(self.id);
                }
            }
        }
        let reservation = Reservation { registry: self, id };
        let started = start.await.ok_or(crate::Error::StreamClosed)?;
        reservation
            .registry
            .finish_start(id, started)
            .ok_or(crate::Error::StreamClosed)?
    }

    pub fn cancel_startup(&mut self) -> bool {
        let before = self.inner.len();
        self.inner.retain(|_, slot| matches!(slot, Entry::Ready(_)));
        self.inner.len() != before
    }

    pub fn remove_client(&mut self, id: DebugAdapterId) {
        if let Some(Entry::Starting(cancel)) = self.inner.remove(id) {
            let _ = cancel.send(());
        }
    }

    pub fn get_client(&self, id: DebugAdapterId) -> Option<&Client> {
        match self.inner.get(id)? {
            Entry::Ready(client) => Some(client),
            Entry::Starting(_) => None,
        }
    }

    pub fn get_client_mut(&mut self, id: DebugAdapterId) -> Option<&mut Client> {
        match self.inner.get_mut(id)? {
            Entry::Ready(client) => Some(client),
            Entry::Starting(_) => None,
        }
    }

    pub fn get_active_client(&self) -> Option<&Client> {
        self.current_client_id.and_then(|id| self.get_client(id))
    }

    pub fn get_active_client_mut(&mut self) -> Option<&mut Client> {
        self.current_client_id
            .and_then(|id| self.get_client_mut(id))
    }

    pub fn set_active_client(&mut self, id: DebugAdapterId) {
        if self.current_client_id != Some(id) {
            if let Some(client) = self.get_active_client_mut() {
                client.invalidate_selection_requests();
            }
        }
        if self.get_client(id).is_some() {
            self.current_client_id = Some(id);
        } else {
            self.current_client_id = None;
        }
    }

    pub fn unset_active_client(&mut self) {
        if let Some(client) = self.get_active_client_mut() {
            client.invalidate_selection_requests();
        }
        self.current_client_id = None;
    }

    pub fn current_stack_frame(&self) -> Option<&StackFrame> {
        self.get_active_client()
            .and_then(|debugger| debugger.current_stack_frame())
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

slotmap::new_key_type! {
    pub struct DebugAdapterId;
}

impl fmt::Display for DebugAdapterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    fn add_client(registry: &mut Registry) -> DebugAdapterId {
        registry.inner.insert_with_key(|id| {
            let (client, _incoming) = Client::streams(
                Box::new(BufReader::new(tokio::io::empty())),
                Box::new(tokio::io::sink()),
                None,
                id,
                None,
            )
            .unwrap();
            Entry::Ready(Box::new(client))
        })
    }

    #[tokio::test]
    async fn switching_adapters_away_and_back_invalidates_old_variables_selection() {
        let mut registry = Registry::new();
        let first = add_client(&mut registry);
        let second = add_client(&mut registry);
        registry.set_active_client(first);
        let selected = registry.get_active_client().unwrap().selection_guard();
        let stopped = registry.get_active_client().unwrap().stop_guard();
        registry.set_active_client(first);
        assert!(
            selected.is_current(),
            "reselecting the same adapter preserves valid work"
        );
        registry.set_active_client(second);
        registry.set_active_client(first);
        assert!(!selected.is_current());
        assert!(
            stopped.is_current(),
            "thread stack caches still belong to the same stop"
        );
        let selected = registry.get_active_client().unwrap().selection_guard();
        registry.unset_active_client();
        assert!(!selected.is_current());
    }
}
