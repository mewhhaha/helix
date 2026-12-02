use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Weak,
};

use globset::{GlobBuilder, GlobSetBuilder};
use tokio::sync::mpsc;

use crate::{lsp, Client, LanguageServerId};

enum Event {
    File {
        path: PathBuf,
        typ: lsp::FileChangeType,
    },
    Register {
        client_id: LanguageServerId,
        client: Weak<Client>,
        registration_id: String,
        options: lsp::DidChangeWatchedFilesRegistrationOptions,
    },
    Unregister {
        client_id: LanguageServerId,
        registration_id: String,
    },
    RemoveClient {
        client_id: LanguageServerId,
    },
}

#[derive(Default)]
struct ClientState {
    client: Weak<Client>,
    registered: HashMap<String, Watchers>,
}

struct Globs {
    absolute: globset::GlobSet,
    relative: HashMap<PathBuf, globset::GlobSet>,
}

struct Watchers(HashMap<lsp::WatchKind, Globs>);

impl Watchers {
    fn new(options: lsp::DidChangeWatchedFilesRegistrationOptions) -> Result<Self, globset::Error> {
        let mut groups = HashMap::<_, (GlobSetBuilder, HashMap<PathBuf, GlobSetBuilder>)>::new();
        for watcher in options.watchers {
            let kind = watcher.kind.unwrap_or_else(lsp::WatchKind::all);
            let (absolute, relative) = groups
                .entry(kind)
                .or_insert_with(|| (GlobSetBuilder::new(), HashMap::new()));
            let (pattern, builder) = match watcher.glob_pattern {
                lsp::GlobPattern::String(pattern) => (pattern, absolute),
                lsp::GlobPattern::Relative(pattern) => {
                    let uri = match pattern.base_uri {
                        lsp::OneOf::Left(folder) => folder.uri,
                        lsp::OneOf::Right(uri) => uri,
                    };
                    let Ok(base) = uri.to_file_path() else {
                        log::warn!("Ignoring file watcher with a non-file base URI: {uri}");
                        continue;
                    };
                    (
                        pattern.pattern,
                        relative.entry(base).or_insert_with(GlobSetBuilder::new),
                    )
                }
            };
            // LSP globs match `*` and `?` within one path segment.
            match GlobBuilder::new(&pattern).literal_separator(true).build() {
                Ok(glob) => {
                    builder.add(glob);
                }
                Err(err) => log::warn!("Ignoring invalid file watcher glob: {err}"),
            }
        }

        let groups = groups
            .into_iter()
            .map(|(kind, (absolute, relative))| {
                Ok((
                    kind,
                    Globs {
                        absolute: absolute.build()?,
                        relative: relative
                            .into_iter()
                            .map(|(base, builder)| Ok((base, builder.build()?)))
                            .collect::<Result<_, globset::Error>>()?,
                    },
                ))
            })
            .collect::<Result<_, globset::Error>>()?;
        Ok(Self(groups))
    }

    fn is_match(&self, path: &Path, typ: lsp::FileChangeType) -> bool {
        let kind = match typ {
            lsp::FileChangeType::CREATED => lsp::WatchKind::Create,
            lsp::FileChangeType::CHANGED => lsp::WatchKind::Change,
            lsp::FileChangeType::DELETED => lsp::WatchKind::Delete,
            _ => return false,
        };
        self.0
            .iter()
            .any(|(mask, globs)| mask.contains(kind) && globs.is_match(path))
    }
}

impl Globs {
    fn is_match(&self, path: &Path) -> bool {
        self.absolute.is_match(path)
            || self.relative.iter().any(|(base, glob)| {
                path.strip_prefix(base)
                    .is_ok_and(|relative| glob.is_match(relative))
            })
    }
}

/// The Handler uses a dedicated tokio task to respond to file change events by
/// forwarding changes to LSPs that have registered for notifications with a
/// matching glob.
///
/// When an LSP registers for the DidChangeWatchedFiles notification, the
/// Handler is notified by sending the registration details in addition to a
/// weak reference to the LSP client. This is done so that the Handler can have
/// access to the client without preventing the client from being dropped if it
/// is closed and the Handler isn't properly notified.
#[derive(Clone, Debug)]
pub struct Handler {
    tx: mpsc::UnboundedSender<Event>,
}

impl Default for Handler {
    fn default() -> Self {
        Self::new()
    }
}

impl Handler {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(Self::run(rx));
        Self { tx }
    }

    pub fn register(
        &self,
        client_id: LanguageServerId,
        client: Weak<Client>,
        registration_id: String,
        options: lsp::DidChangeWatchedFilesRegistrationOptions,
    ) {
        let _ = self.tx.send(Event::Register {
            client_id,
            client,
            registration_id,
            options,
        });
    }

    pub fn unregister(&self, client_id: LanguageServerId, registration_id: String) {
        let _ = self.tx.send(Event::Unregister {
            client_id,
            registration_id,
        });
    }

    pub fn file_changed(&self, path: PathBuf) {
        self.file_event(path, lsp::FileChangeType::CHANGED);
    }

    pub fn file_created(&self, path: PathBuf) {
        self.file_event(path, lsp::FileChangeType::CREATED);
    }

    pub fn file_deleted(&self, path: PathBuf) {
        self.file_event(path, lsp::FileChangeType::DELETED);
    }

    fn file_event(&self, path: PathBuf, typ: lsp::FileChangeType) {
        let _ = self.tx.send(Event::File { path, typ });
    }

    pub fn remove_client(&self, client_id: LanguageServerId) {
        let _ = self.tx.send(Event::RemoveClient { client_id });
    }

    async fn run(mut rx: mpsc::UnboundedReceiver<Event>) {
        let mut state: HashMap<LanguageServerId, ClientState> = HashMap::new();
        while let Some(event) = rx.recv().await {
            match event {
                Event::File { path, typ } => {
                    log::debug!("Received file event for {:?}", &path);

                    state.retain(|id, client_state| {
                        if !client_state
                            .registered
                            .values()
                            .any(|glob| glob.is_match(&path, typ))
                        {
                            return true;
                        }
                        let Some(client) = client_state.client.upgrade() else {
                            log::warn!("LSP client was dropped: {id}");
                            return false;
                        };
                        let Ok(uri) = lsp::Url::from_file_path(&path) else {
                            return true;
                        };
                        log::debug!(
                            "Sending didChangeWatchedFiles notification to client '{}'",
                            client.name()
                        );
                        client.did_change_watched_files(vec![lsp::FileEvent { uri, typ }]);
                        true
                    });
                }
                Event::Register {
                    client_id,
                    client,
                    registration_id,
                    options: ops,
                } => {
                    log::debug!(
                        "Registering didChangeWatchedFiles for client '{}' with id '{}'",
                        client_id,
                        registration_id
                    );

                    let entry = state.entry(client_id).or_default();
                    entry.client = client;

                    match Watchers::new(ops) {
                        Ok(globset) => {
                            entry.registered.insert(registration_id, globset);
                        }
                        Err(err) => {
                            // Remove any old state for that registration id and
                            // remove the entire client if it's now empty.
                            entry.registered.remove(&registration_id);
                            if entry.registered.is_empty() {
                                state.remove(&client_id);
                            }
                            log::warn!(
                                "Unable to build globset for LSP didChangeWatchedFiles {err}"
                            )
                        }
                    }
                }
                Event::Unregister {
                    client_id,
                    registration_id,
                } => {
                    log::debug!(
                        "Unregistering didChangeWatchedFiles with id '{}' for client '{}'",
                        registration_id,
                        client_id
                    );
                    if let Some(client_state) = state.get_mut(&client_id) {
                        client_state.registered.remove(&registration_id);
                        if client_state.registered.is_empty() {
                            state.remove(&client_id);
                        }
                    }
                }
                Event::RemoveClient { client_id } => {
                    log::debug!("Removing LSP client: {client_id}");
                    state.remove(&client_id);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watchers(patterns: Vec<lsp::GlobPattern>) -> Watchers {
        Watchers::new(lsp::DidChangeWatchedFilesRegistrationOptions {
            watchers: patterns
                .into_iter()
                .map(|glob_pattern| lsp::FileSystemWatcher {
                    glob_pattern,
                    kind: None,
                })
                .collect(),
        })
        .unwrap()
    }

    #[test]
    fn relative_uri_patterns_are_scoped_to_their_base() {
        let base = std::env::temp_dir().join("helix watcher [base]");
        let pattern = lsp::RelativePattern {
            base_uri: lsp::OneOf::Right(lsp::Url::from_directory_path(&base).unwrap()),
            pattern: "*.rs".into(),
        };
        let watchers = watchers(vec![pattern.into()]);

        assert!(watchers.is_match(&base.join("main.rs"), lsp::FileChangeType::CHANGED));
        assert!(!watchers.is_match(&base.join("nested/main.rs"), lsp::FileChangeType::CHANGED));
        assert!(!watchers.is_match(
            &base.with_extension("sibling").join("main.rs"),
            lsp::FileChangeType::CHANGED
        ));
        assert!(!watchers.is_match(&base.join("main.toml"), lsp::FileChangeType::CHANGED));
    }

    #[test]
    fn workspace_folder_and_string_patterns_can_share_a_registration() {
        let base = std::env::temp_dir().join("helix watcher workspace");
        let pattern = lsp::RelativePattern {
            base_uri: lsp::OneOf::Left(lsp::WorkspaceFolder {
                uri: lsp::Url::from_directory_path(&base).unwrap(),
                name: "workspace".into(),
            }),
            pattern: "**/*.{rs,toml}".into(),
        };
        let watchers = watchers(vec![pattern.into(), "**/*.json".to_string().into()]);

        assert!(watchers.is_match(&base.join("main.rs"), lsp::FileChangeType::CHANGED));
        assert!(watchers.is_match(
            &base.join("nested/Cargo.toml"),
            lsp::FileChangeType::CHANGED
        ));
        assert!(watchers.is_match(
            &base.with_extension("other").join("config.json"),
            lsp::FileChangeType::CHANGED
        ));
        assert!(!watchers.is_match(
            &base.with_extension("other").join("main.rs"),
            lsp::FileChangeType::CHANGED
        ));
    }

    #[test]
    fn non_file_relative_bases_do_not_watch_local_files() {
        let pattern = lsp::RelativePattern {
            base_uri: lsp::OneOf::Right(lsp::Url::parse("https://example.com/workspace/").unwrap()),
            pattern: "**/*".into(),
        };
        let watchers = watchers(vec![pattern.into()]);

        assert!(!watchers.is_match(
            &std::env::temp_dir().join("main.rs"),
            lsp::FileChangeType::CHANGED
        ));
    }

    #[test]
    fn registration_masks_apply_per_pattern() {
        let base = std::env::temp_dir();
        use lsp::{FileChangeType as T, WatchKind as K};
        let patterns = [
            ("create", Some(K::Create)),
            ("change", Some(K::Change)),
            ("delete", Some(K::Delete)),
            ("all", None),
        ];
        for (name, kind) in patterns {
            let watchers = Watchers::new(lsp::DidChangeWatchedFilesRegistrationOptions {
                watchers: vec![
                    lsp::FileSystemWatcher {
                        glob_pattern: format!("**/{name}").into(),
                        kind,
                    },
                    lsp::FileSystemWatcher {
                        glob_pattern: lsp::RelativePattern {
                            base_uri: lsp::OneOf::Right(
                                lsp::Url::from_directory_path(&base).unwrap(),
                            ),
                            pattern: "relative".into(),
                        }
                        .into(),
                        kind: Some(K::Create | K::Delete),
                    },
                ],
            })
            .unwrap();
            for (typ, flag) in [
                (T::CREATED, K::Create),
                (T::CHANGED, K::Change),
                (T::DELETED, K::Delete),
            ] {
                assert_eq!(
                    watchers.is_match(&base.join(name), typ),
                    kind.is_none_or(|k| k.contains(flag))
                );
                assert_eq!(
                    watchers.is_match(&base.join("relative"), typ),
                    flag != K::Change
                );
            }
        }
    }

    #[test]
    fn handler_preserves_each_file_operation() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handler = Handler { tx };
        let path = PathBuf::from("a.rs");
        handler.file_created(path.clone());
        handler.file_changed(path.clone());
        handler.file_deleted(path.clone());
        for expected in [
            lsp::FileChangeType::CREATED,
            lsp::FileChangeType::CHANGED,
            lsp::FileChangeType::DELETED,
        ] {
            assert!(
                matches!(rx.try_recv(), Ok(Event::File {path: actual, typ}) if actual == path && typ == expected)
            );
        }
    }
}
