use futures_util::stream::FuturesUnordered;
use std::collections::HashSet;
use std::mem;
use std::time::Duration;
use tokio::time::Instant;
use tokio_stream::StreamExt;

use helix_core::diagnostic::DiagnosticProvider;
use helix_core::syntax::config::LanguageServerFeature;
use helix_core::Uri;
use helix_event::{cancelable_future, register_hook, send_blocking};
use helix_lsp::{lsp, LanguageServerId};
use helix_view::document::Mode;
use helix_view::events::{
    DiagnosticsDidChange, DocumentDidChange, DocumentDidOpen, LanguageServerInitialized,
};
use helix_view::handlers::diagnostics::DiagnosticEvent;
use helix_view::handlers::lsp::{PullAllDocumentsDiagnosticsEvent, PullDiagnosticsEvent};
use helix_view::handlers::Handlers;
use helix_view::{Document, DocumentId, Editor};

use crate::events::OnModeSwitch;
use crate::job;

pub(super) fn register_hooks(handlers: &Handlers) {
    register_hook!(move |event: &mut DiagnosticsDidChange<'_>| {
        if event.editor.mode != Mode::Insert {
            for (view, _) in event.editor.tree.views_mut() {
                send_blocking(&view.diagnostics_handler.events, DiagnosticEvent::Refresh)
            }
        }
        Ok(())
    });
    register_hook!(move |event: &mut OnModeSwitch<'_, '_>| {
        for (view, _) in event.cx.editor.tree.views_mut() {
            view.diagnostics_handler.active = event.new_mode != Mode::Insert;
        }
        Ok(())
    });

    let tx = handlers.pull_diagnostics.clone();
    let tx_all_documents = handlers.pull_all_documents_diagnostics.clone();
    register_hook!(move |event: &mut DocumentDidChange<'_>| {
        if event
            .doc
            .has_language_server_with_feature(LanguageServerFeature::PullDiagnostics)
            && !event.ghost_transaction
        {
            // Cancel the ongoing request, if present.
            event.doc.pull_diagnostic_controller.cancel();
            let document_id = event.doc.id();
            send_blocking(&tx, PullDiagnosticsEvent { document_id });

            let inter_file_servers: HashSet<_> = event
                .doc
                .language_servers_with_feature(LanguageServerFeature::PullDiagnostics)
                .filter(|language_server| {
                    language_server
                        .capabilities()
                        .diagnostic_provider
                        .as_ref()
                        .is_some_and(|diagnostic_provider| match diagnostic_provider {
                            lsp::DiagnosticServerCapabilities::Options(options) => {
                                options.inter_file_dependencies
                            }

                            lsp::DiagnosticServerCapabilities::RegistrationOptions(options) => {
                                options.diagnostic_options.inter_file_dependencies
                            }
                        })
                })
                .map(|language_server| language_server.id())
                .collect();

            if !inter_file_servers.is_empty() {
                send_blocking(
                    &tx_all_documents,
                    PullAllDocumentsDiagnosticsEvent {
                        language_servers: inter_file_servers,
                    },
                );
            }
        }
        Ok(())
    });

    register_hook!(move |event: &mut DocumentDidOpen<'_>| {
        request_document_diagnostics(event.editor, event.doc);

        Ok(())
    });

    register_hook!(move |event: &mut LanguageServerInitialized<'_>| {
        let doc_ids: Vec<_> = event.editor.documents.keys().copied().collect();

        for doc_id in doc_ids {
            request_document_diagnostics(event.editor, doc_id);
        }

        Ok(())
    });
}

#[derive(Debug, Default)]
pub(super) struct PullDiagnosticsHandler {
    document_ids: HashSet<DocumentId>,
}

impl helix_event::AsyncHook for PullDiagnosticsHandler {
    type Event = PullDiagnosticsEvent;

    fn handle_event(
        &mut self,
        event: Self::Event,
        _timeout: Option<tokio::time::Instant>,
    ) -> Option<tokio::time::Instant> {
        self.document_ids.insert(event.document_id);
        Some(Instant::now() + Duration::from_millis(250))
    }

    fn finish_debounce(&mut self) {
        let document_ids = mem::take(&mut self.document_ids);
        job::dispatch_blocking(move |editor, _| {
            for document_id in document_ids {
                request_document_diagnostics(editor, document_id);
            }
        })
    }
}

#[derive(Debug, Default)]
pub(super) struct PullAllDocumentsDiagnosticHandler {
    language_servers: HashSet<LanguageServerId>,
}

impl helix_event::AsyncHook for PullAllDocumentsDiagnosticHandler {
    type Event = PullAllDocumentsDiagnosticsEvent;

    fn handle_event(
        &mut self,
        event: Self::Event,
        timeout: Option<tokio::time::Instant>,
    ) -> Option<tokio::time::Instant> {
        if event.language_servers.is_empty() {
            return timeout;
        }
        self.language_servers.extend(event.language_servers);
        Some(Instant::now() + Duration::from_secs(1))
    }

    fn finish_debounce(&mut self) {
        let language_servers = mem::take(&mut self.language_servers);
        if language_servers.is_empty() {
            return;
        }
        job::dispatch_blocking(move |editor, _| {
            for doc in editor.documents_mut() {
                request_diagnostics(doc, Some(&language_servers));
            }
        })
    }
}

fn request_diagnostics(doc: &mut Document, servers: Option<&HashSet<LanguageServerId>>) {
    let Some(uri) = doc.uri() else { return };
    let mut seen = HashSet::new();
    let mut futures: FuturesUnordered<_> = doc
        .language_servers_with_feature(LanguageServerFeature::PullDiagnostics)
        .filter(|ls| servers.is_none_or(|ids| ids.contains(&ls.id())) && seen.insert(ls.id()))
        .filter_map(|language_server| {
            let language_server_id = language_server.id();
            let future = language_server.text_document_diagnostic(
                doc.identifier(),
                doc.previous_diagnostic_ids
                    .get(&language_server_id)
                    .cloned(),
            )?;

            let identifier = language_server
                .capabilities()
                .diagnostic_provider
                .as_ref()
                .and_then(|diagnostic_provider| match diagnostic_provider {
                    lsp::DiagnosticServerCapabilities::Options(options) => {
                        options.identifier.clone()
                    }
                    lsp::DiagnosticServerCapabilities::RegistrationOptions(options) => {
                        options.diagnostic_options.identifier.clone()
                    }
                });

            let provider = DiagnosticProvider::Lsp {
                server_id: language_server_id,
                identifier,
            };

            Some(async move {
                let result = future.await;

                (result, provider)
            })
        })
        .collect();

    if futures.is_empty() {
        return;
    }

    let doc_id = doc.id();
    let version = doc.version();
    let cancel = doc.pull_diagnostic_controller.restart();
    tokio::spawn(async move {
        let mut retry_language_servers = HashSet::new();
        loop {
            match cancelable_future(futures.next(), &cancel).await {
                Some(Some((Ok(result), provider))) => {
                    let cancel = cancel.clone();
                    let uri = uri.clone();
                    job::dispatch(move |editor, _| {
                        if editor
                            .document(doc_id)
                            .is_some_and(|doc| response_is_current(doc, version, &uri, &cancel))
                        {
                            handle_pull_diagnostics_response(editor, result, provider, uri, doc_id);
                        }
                    })
                    .await;
                }
                Some(Some((Err(err), DiagnosticProvider::Lsp { server_id, .. }))) => {
                    let parsed_cancellation_data = if let helix_lsp::Error::Rpc(error) = err {
                        error.data.and_then(|data| {
                            serde_json::from_value::<lsp::DiagnosticServerCancellationData>(data)
                                .ok()
                        })
                    } else {
                        log::error!("Pull diagnostic request failed: {err}");
                        continue;
                    };
                    if parsed_cancellation_data.is_some_and(|data| data.retrigger_request) {
                        retry_language_servers.insert(server_id);
                    }
                }
                Some(None) => break,
                // The request was cancelled.
                None => return,
            }
        }

        if !retry_language_servers.is_empty() {
            tokio::time::sleep(Duration::from_millis(500)).await;

            job::dispatch(move |editor, _| {
                if let Some(doc) = editor.document_mut(doc_id) {
                    if response_is_current(doc, version, &uri, &cancel) {
                        request_diagnostics(doc, Some(&retry_language_servers));
                    }
                }
            })
            .await;
        }
    });
}

pub fn request_all_document_diagnostics_for_language_server(
    editor: &mut Editor,
    server_id: LanguageServerId,
) {
    let servers = HashSet::from([server_id]);
    for doc in editor.documents_mut() {
        request_diagnostics(doc, Some(&servers));
    }
}

pub fn request_document_diagnostics(editor: &mut Editor, doc_id: DocumentId) {
    if let Some(doc) = editor.document_mut(doc_id) {
        request_diagnostics(doc, None);
    }
}

fn response_is_current(
    doc: &Document,
    version: i32,
    uri: &Uri,
    cancel: &helix_event::TaskHandle,
) -> bool {
    !cancel.is_canceled() && doc.version() == version && doc.path() == uri.as_path()
}

fn handle_pull_diagnostics_response(
    editor: &mut Editor,
    result: lsp::DocumentDiagnosticReportResult,
    provider: DiagnosticProvider,
    uri: Uri,
    document_id: DocumentId,
) {
    match result {
        lsp::DocumentDiagnosticReportResult::Report(report) => {
            let result_id = match report {
                lsp::DocumentDiagnosticReport::Full(report) => {
                    editor.handle_lsp_diagnostics(
                        &provider,
                        uri,
                        None,
                        report.full_document_diagnostic_report.items,
                    );

                    report.full_document_diagnostic_report.result_id
                }
                lsp::DocumentDiagnosticReport::Unchanged(report) => {
                    Some(report.unchanged_document_diagnostic_report.result_id)
                }
            };

            if let Some(doc) = editor.document_mut(document_id) {
                let server_id = provider
                    .language_server_id()
                    .expect("pull diagnostics always originate from an LSP");
                match result_id {
                    Some(result_id) => {
                        doc.previous_diagnostic_ids.insert(server_id, result_id);
                    }
                    None => {
                        doc.previous_diagnostic_ids.remove(&server_id);
                    }
                }
            };
        }
        lsp::DocumentDiagnosticReportResult::Partial(_) => {}
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use arc_swap::ArcSwap;
    use helix_core::{syntax, Rope, Transaction};
    use helix_view::{editor::Config, ViewId};
    use std::sync::Arc;

    fn document() -> Document {
        let mut doc = Document::from(
            Rope::from_str("text"),
            None,
            Arc::new(ArcSwap::from_pointee(Config::default())),
            Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
        );
        doc.set_path(Some(&std::env::temp_dir().join("pull-diagnostics.rs")));
        doc.ensure_view_init(ViewId::default());
        doc
    }

    #[tokio::test]
    async fn inapplicable_refresh_preserves_in_flight_request() {
        let mut doc = document();
        let pending = doc.pull_diagnostic_controller.restart();
        for servers in [HashSet::new(), HashSet::from([LanguageServerId::default()])] {
            request_diagnostics(&mut doc, Some(&servers));
            assert!(!pending.is_canceled());
        }
        request_diagnostics(&mut doc, None);
        assert!(!pending.is_canceled());
    }

    #[tokio::test]
    async fn queued_response_requires_live_generation_version_and_path() {
        let mut doc = document();
        let version = doc.version();
        let uri = doc.uri().unwrap();
        let old = doc.pull_diagnostic_controller.restart();
        let current = doc.pull_diagnostic_controller.restart();
        assert!(!response_is_current(&doc, version, &uri, &old));
        assert!(response_is_current(&doc, version, &uri, &current));

        // Use an independent live handle to exercise the other two checks.
        let mut controller = helix_event::TaskController::new();
        let live = controller.restart();
        let edit = Transaction::change(doc.text(), [(0, 0, Some("x".into()))].into_iter());
        doc.apply(&edit, ViewId::default());
        assert!(!response_is_current(&doc, version, &uri, &live));
        let version = doc.version();
        doc.set_path(Some(&std::env::temp_dir().join("other-diagnostics.rs")));
        assert!(!response_is_current(&doc, version, &uri, &live));
    }
}
