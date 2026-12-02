//! Non-interactive local review commands. No terminal or language server starts.

use std::{
    collections::BTreeMap,
    fs::File,
    io::Read,
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use helix_core::{encoding::Encoding, Rope};
mod anchor;
mod store;

use anchor::{CommentAnchor, CommentSide};
use helix_view::document::read_to_string;
use serde_json::{json, Value};
use store::{content_hash, default_author, ReviewSession, ReviewSnapshot, ReviewStore};

const HELP: &str = "\
Local review threads for Helix and agents. All results are JSON.

USAGE:
    hx review status [DIR] [--all]
    hx review clean [DIR] [--resolved] [--dry-run]
    hx review start FILE [--target REF] [--pr URL]
    hx review list FILE [--review ID | --all]
    hx review add FILE [--review ID] --line N [--end-line N]
        [--start-column N] [--end-column N] [--side current|base]
        [--quote TEXT] [--expected-head SHA] [--expected-hash SHA256]
        [--author NAME] (--body TEXT | --body-file FILE|-)
    hx review reply FILE --thread ID [--author NAME] (--body TEXT | --body-file FILE|-)
    hx review edit FILE --message ID (--body TEXT | --body-file FILE|-)
    hx review resolve FILE --thread ID
    hx review reopen FILE --thread ID
    hx review remove FILE --message ID

Start captures the target, merge base, HEAD and file hashes. Starting again
refreshes that snapshot while retaining thread IDs and original anchors.
Add requires the file and HEAD to still match the captured snapshot.
Lines/columns are 1-based; columns count Unicode characters. End lines are
inclusive and an explicit end column is exclusive. Omitted columns select
whole lines. Deleted-text positions use the base file's line numbers.
Status counts every review and thread. --all also includes the review sessions.
Clean removes empty sidecars and orphan locks. --resolved includes sidecars
with only resolved threads. Use --dry-run to preview the paths.
Authors default to HELIX_REVIEW_AUTHOR, USER, USERNAME, then 'user'.
Comments remain local in FILE.review.json. No command publishes to GitHub.
";

struct Arguments {
    command: String,
    source: PathBuf,
    options: BTreeMap<String, String>,
}

fn command_options(command: &str) -> Option<&'static [&'static str]> {
    Some(match command {
        "status" => &["all"],
        "clean" => &["resolved", "dry-run"],
        "start" => &["target", "pr"],
        "list" => &["review", "all"],
        "add" => &[
            "review",
            "line",
            "end-line",
            "start-column",
            "end-column",
            "side",
            "quote",
            "expected-head",
            "expected-hash",
            "author",
            "body",
            "body-file",
        ],
        "reply" => &["thread", "author", "body", "body-file"],
        "edit" => &["message", "body", "body-file"],
        "resolve" | "reopen" => &["thread"],
        "remove" => &["message"],
        _ => return None,
    })
}

/// Disambiguate review commands when the directory also contains a path named `review`.
pub fn is_subcommand(command: &str) -> bool {
    matches!(command, "help" | "--help" | "-h") || command_options(command).is_some()
}

impl Arguments {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Self>> {
        let Some(command) = args.next() else {
            return Ok(None);
        };
        if matches!(command.as_str(), "help" | "--help" | "-h") {
            return Ok(None);
        }
        let allowed = command_options(&command)
            .with_context(|| format!("Unknown review command '{command}'; use hx review --help"))?;
        let directory = matches!(command.as_str(), "status" | "clean");
        let mut args = args.peekable();
        let source = if directory && args.peek().is_none_or(|arg| arg.starts_with("--")) {
            ".".into()
        } else {
            args.next().context("Specify the source file")?
        };
        if matches!(source.as_str(), "--help" | "-h") {
            return Ok(None);
        }
        ensure!(
            !source.starts_with("--"),
            "Specify FILE before review options"
        );
        let source = helix_stdx::path::canonicalize(PathBuf::from(source));
        if directory {
            ensure!(source.is_dir(), "Review root must be an existing directory");
        } else {
            ensure!(
                !source.is_dir() && source.parent().is_some_and(Path::is_dir),
                "Review source must be a file with an existing parent directory"
            );
        }
        let mut options = BTreeMap::new();
        while let Some(arg) = args.next() {
            if matches!(arg.as_str(), "--help" | "-h") {
                return Ok(None);
            }
            let name = arg
                .strip_prefix("--")
                .context("Expected a --review-option")?;
            ensure!(
                allowed.contains(&name),
                "Unknown option {arg} for review {command}"
            );
            let value = if matches!(name, "all" | "resolved" | "dry-run") {
                String::new()
            } else {
                args.next()
                    .with_context(|| format!("Missing value for {arg}"))?
            };
            ensure!(
                options.insert(name.into(), value).is_none(),
                "Duplicate option {arg}"
            );
        }
        Ok(Some(Self {
            command,
            source,
            options,
        }))
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.options.get(name).map(String::as_str)
    }

    fn required(&self, name: &str) -> Result<&str> {
        self.get(name).with_context(|| format!("Missing --{name}"))
    }

    fn number(&self, name: &str) -> Result<u64> {
        self.required(name)?
            .parse()
            .with_context(|| format!("Invalid --{name}"))
    }

    fn author(&self) -> String {
        self.get("author")
            .map(str::to_owned)
            .unwrap_or_else(default_author)
    }

    fn body(&self) -> Result<String> {
        match (self.get("body"), self.get("body-file")) {
            (Some(body), None) => Ok(body.into()),
            (None, Some(path)) => {
                let mut body = String::new();
                let reader: Box<dyn Read> = if path == "-" {
                    Box::new(std::io::stdin())
                } else {
                    Box::new(File::open(path)?)
                };
                reader.take(8 * 1024 * 1024 + 1).read_to_string(&mut body)?;
                ensure!(body.len() <= 8 * 1024 * 1024, "Review message is too large");
                Ok(body)
            }
            _ => bail!("Specify exactly one of --body or --body-file"),
        }
    }
}

fn source_text(args: &Arguments) -> Result<(Rope, &'static Encoding)> {
    let mut file = match File::open(&args.source) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Rope::new(), helix_core::encoding::UTF_8))
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        file.metadata()?.len() <= 64 * 1024 * 1024,
        "Review source is too large"
    );
    let (text, encoding, _) = read_to_string(&mut file, None)?;
    ensure!(!text.contains('\0'), "Review source is binary");
    Ok((Rope::from_str(&text), encoding))
}

fn snapshot(args: &Arguments, text: &Rope, encoding: &'static Encoding) -> Result<ReviewSession> {
    let target = args.get("target").unwrap_or("HEAD");
    let mut controller = helix_event::TaskController::new();
    let cancel = controller.restart();
    // CLI operation never prompts or executes repository-local Git filters.
    let prepared = helix_vcs::DiffProviderRegistry::default().review_base(
        &args.source,
        target,
        false,
        &cancel,
    )?;
    let (base, _, _) = read_to_string(&mut prepared.bytes.as_slice(), Some(encoding))?;
    Ok(ReviewSession::new(
        target.into(),
        prepared.revision.branch,
        args.get("pr").map(str::to_owned),
        ReviewSnapshot {
            target_commit: Some(prepared.revision.target_commit),
            base_commit: Some(prepared.revision.base_commit),
            head_commit: Some(prepared.revision.head_commit),
            content_hash: content_hash(text.slice(..)),
            base_content_hash: Some(content_hash(Rope::from_str(&base).slice(..))),
        },
    ))
}

fn base_text(
    args: &Arguments,
    review: &ReviewSession,
    encoding: &'static Encoding,
) -> Result<Rope> {
    let commit = review
        .snapshot
        .base_commit
        .as_deref()
        .unwrap_or(&review.target);
    let mut controller = helix_event::TaskController::new();
    let cancel = controller.restart();
    let bytes = helix_vcs::DiffProviderRegistry::default().revision_file(
        &args.source,
        commit,
        false,
        &cancel,
    )?;
    let (text, _, _) = read_to_string(&mut bytes.as_slice(), Some(encoding))?;
    Ok(Rope::from_str(&text))
}

fn selected_review<'a>(args: &Arguments, store: &'a ReviewStore) -> Result<&'a ReviewSession> {
    match args.get("review") {
        Some(id) => store.session(id),
        None => store.active(),
    }
    .context("No matching review; use hx review start FILE --target REF first")
}

fn line_range(args: &Arguments, text: &Rope) -> Result<Range<usize>> {
    let line = usize::try_from(args.number("line")?)?;
    let end_line = args
        .get("end-line")
        .map(str::parse::<usize>)
        .transpose()?
        .unwrap_or(line);
    ensure!(
        line != 0 && line <= end_line && end_line <= text.len_lines(),
        "Review line range is outside the file"
    );
    let start_line = text.line(line - 1);
    let start_column = args
        .get("start-column")
        .map(str::parse::<usize>)
        .transpose()?
        .unwrap_or(1);
    ensure!(
        start_column != 0 && start_column <= start_line.len_chars() + 1,
        "Start column is outside the line"
    );
    let start = text.line_to_char(line - 1) + start_column - 1;
    let end = if let Some(column) = args.get("end-column") {
        let column: usize = column.parse()?;
        ensure!(
            column != 0 && column <= text.line(end_line - 1).len_chars() + 1,
            "End column is outside the line"
        );
        text.line_to_char(end_line - 1) + column - 1
    } else {
        text.line_to_char(end_line.min(text.len_lines()))
    };
    ensure!(start <= end, "Review range is reversed");
    Ok(start..end)
}

fn base_line_visible(base: &Rope, hunks: &[helix_vcs::Hunk], position: usize) -> bool {
    let line = base.char_to_line(position) as u32;
    // A trailing newline creates a sentinel line that the renderer omits.
    if base.line(line as usize).len_chars() == 0 {
        return false;
    }
    let next = hunks.partition_point(|hunk| hunk.before.end <= line);
    hunks
        .get(next)
        .is_some_and(|hunk| hunk.before.contains(&line))
}

fn add(args: &Arguments) -> Result<Value> {
    let (text, encoding) = source_text(args)?;
    let body = args.body()?;
    ReviewStore::transaction(&args.source, |store| {
        let review = selected_review(args, store)?.clone();
        let hash = content_hash(text.slice(..));
        ensure!(
            hash == review.snapshot.content_hash,
            "Source changed since review start; start the review again before adding findings"
        );
        if let Some(expected) = args.get("expected-hash") {
            ensure!(
                hash == expected,
                "Reviewed file hash does not match --expected-hash"
            );
        }
        let mut controller = helix_event::TaskController::new();
        let cancel = controller.restart();
        let current =
            helix_vcs::DiffProviderRegistry::default().head_commit(&args.source, false, &cancel)?;
        ensure!(
            review.snapshot.head_commit.as_deref() == Some(current.as_str()),
            "HEAD changed since review start; start the review again before adding findings"
        );
        if let Some(expected) = args.get("expected-head") {
            ensure!(current == expected, "HEAD does not match --expected-head");
        }
        let (side, selected_text) = match args.get("side").unwrap_or("current") {
            "current" => (CommentSide::Current, text.clone()),
            "base" => {
                let base = base_text(args, &review, encoding)?;
                if let Some(expected) = &review.snapshot.base_content_hash {
                    ensure!(
                        &content_hash(base.slice(..)) == expected,
                        "Base content changed; re-run hx review start before adding findings"
                    );
                }
                (CommentSide::Base, base)
            }
            _ => bail!("--side must be current or base"),
        };
        let range = line_range(args, &selected_text)?;
        if side == CommentSide::Base {
            let hunks = helix_vcs::diff_hunks(&selected_text, &text)
                .context("File is too large to diff")?;
            ensure!(base_line_visible(&selected_text, &hunks, range.start),
                "Base-side comments must start on a removed or replaced line; use --side current for unchanged lines");
        }
        if let Some(quote) = args.get("quote") {
            ensure!(
                selected_text
                    .slice(range.clone())
                    .to_string()
                    .contains(quote),
                "Quoted code does not match the selected range"
            );
        }
        let anchor = CommentAnchor::new(
            side,
            (side == CommentSide::Base).then(|| review.target.clone()),
            selected_text.slice(..),
            range,
        );
        ensure!(
            content_hash(source_text(args)?.0.slice(..)) == hash,
            "Source changed while preparing the finding; retry"
        );
        let id = store.add(&review.id, anchor, args.author(), body)?;
        Ok(json!({ "review_id": review.id, "thread": store.thread(id) }))
    })
}

fn list(args: &Arguments) -> Result<Value> {
    let store = ReviewStore::load(&args.source)?;
    ensure!(
        args.get("review").is_none() || args.get("all").is_none(),
        "Use --review or --all"
    );
    let selected = if args.get("all").is_some()
        || (args.get("review").is_none() && store.active().is_none())
    {
        None
    } else {
        Some(selected_review(args, &store)?.id.clone())
    };
    let (text, encoding) = source_text(args)?;
    struct Base {
        text: Rope,
        hunks: std::cell::OnceCell<Option<Vec<helix_vcs::Hunk>>>,
    }
    let selected_threads: Vec<_> = store
        .data()
        .threads
        .iter()
        .filter(|t| selected.as_ref().is_none_or(|id| *id == t.review_id))
        .collect();
    let mut locations = anchor::locate_threads(
        text.slice(..),
        selected_threads
            .iter()
            .copied()
            .filter(|t| t.anchor.side == CommentSide::Current),
    )?;
    let mut by_base = BTreeMap::new();
    for &thread in &selected_threads {
        if thread.anchor.side == CommentSide::Base {
            by_base
                .entry(&thread.review_id)
                .or_insert_with(Vec::new)
                .push(thread);
        }
    }
    let mut bases = BTreeMap::new();
    let mut base_errors = BTreeMap::<String, String>::new();
    for (id, threads) in by_base {
        let base = match base_text(args, store.session(id).unwrap(), encoding) {
            Ok(base) => base,
            Err(error) => {
                base_errors.insert(id.clone(), format!("{error:#}"));
                continue;
            }
        };
        locations.extend(anchor::locate_threads(base.slice(..), threads)?);
        bases.insert(
            id,
            Base {
                text: base,
                hunks: Default::default(),
            },
        );
    }
    let mut threads = Vec::new();
    for thread in selected_threads {
        let base = if thread.anchor.side == CommentSide::Base {
            bases.get(&thread.review_id)
        } else {
            None
        };
        let selected_text = match thread.anchor.side {
            CommentSide::Current => Some(&text),
            CommentSide::Base => base.map(|b| &b.text),
        };
        let outcome = locations.get(&thread.id);
        let located = outcome.and_then(anchor::LocateOutcome::range);
        let location = located.zip(selected_text).map(|(range, text)| {
            let start_line = text.char_to_line(range.start);
            let end_pos = range.end.saturating_sub(usize::from(!range.is_empty()));
            let end_line = text.char_to_line(end_pos);
            json!({ "range": range, "start_line": start_line + 1, "end_line": end_line + 1, "start_column": range.start - text.line_to_char(start_line) + 1 })
        });
        let status = match (thread.resolved, located, base) {
            (true, _, _) => "resolved",
            (_, _, None) if thread.anchor.side == CommentSide::Base => "base_unavailable",
            (_, None, _) if outcome == Some(&anchor::LocateOutcome::SearchExhausted) => {
                "search_exhausted"
            }
            (_, None, _) => "outdated",
            (_, Some(range), Some(base)) => match base
                .hunks
                .get_or_init(|| helix_vcs::diff_hunks(&base.text, &text))
            {
                None => "diff_unavailable",
                Some(hunks) if !base_line_visible(&base.text, hunks, range.start) => "outside_diff",
                Some(_) => "open",
            },
            _ => "open",
        };
        threads.push(json!({
            "thread": thread,
            "status": status,
            "relocated": located.is_some_and(|range| *range != thread.original_anchor.range),
            "location": location,
        }));
    }
    Ok(
        json!({ "source": args.source, "active_review": store.data().active_review, "reviews": store.data().reviews, "threads": threads, "base_errors": base_errors }),
    )
}

fn review_paths(root: &Path, include_locks: bool) -> Result<Vec<PathBuf>> {
    let mut dirs = vec![root.to_owned()];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in
            std::fs::read_dir(&dir).with_context(|| format!("Cannot scan {}", dir.display()))?
        {
            let entry = entry?;
            let kind = entry.file_type()?;
            let name = entry.file_name();
            if kind.is_dir() {
                if name != ".git" && name != "target" {
                    dirs.push(entry.path());
                }
            } else if kind.is_file() {
                let bytes = name.as_encoded_bytes();
                if bytes.ends_with(b".review.json") && bytes.len() > b".review.json".len()
                    || include_locks && bytes.ends_with(b".review.json.lock")
                {
                    let path = entry.path();
                    ensure!(
                        path.to_str().is_some(),
                        "Review path cannot be represented in JSON: {}",
                        path.display()
                    );
                    files.push(path);
                }
            }
        }
    }
    files.sort();
    Ok(files)
}

fn status(args: &Arguments) -> Result<Value> {
    let mut files = Vec::new();
    let (mut reviews, mut threads, mut resolved) = (0, 0, 0);
    for sidecar in review_paths(&args.source, false)? {
        let source = sidecar.with_extension("").with_extension("");
        let store = ReviewStore::load(&source)
            .with_context(|| format!("Cannot load {}", sidecar.display()))?;
        let data = store.data();
        let done = data.threads.iter().filter(|thread| thread.resolved).count();
        let mut summary = json!({
            "source": source, "sidecar": sidecar, "active_review": data.active_review,
            "review_count": data.reviews.len(), "thread_count": data.threads.len(),
            "open_threads": data.threads.len() - done, "resolved_threads": done
        });
        if args.get("all").is_some() {
            summary["reviews"] = json!(data.reviews);
        }
        files.push(summary);
        reviews += data.reviews.len();
        threads += data.threads.len();
        resolved += done;
    }
    Ok(json!({"root": args.source, "files": files, "totals": {
        "file_count": files.len(), "review_count": reviews, "thread_count": threads,
        "open_threads": threads - resolved, "resolved_threads": resolved
    }}))
}

fn clean(args: &Arguments) -> Result<Value> {
    let dry_run = args.get("dry-run").is_some();
    let resolved = args.get("resolved").is_some();
    let mut paths = Vec::new();
    let candidates = review_paths(&args.source, true)?;
    for path in &candidates {
        if path.extension().is_some_and(|ext| ext == "lock") {
            let sidecar = path.with_extension("");
            if (dry_run && paths.binary_search(&sidecar).is_ok())
                || ReviewStore::clean_orphan_lock(path, dry_run)?
            {
                paths.push(path.clone());
            }
            continue;
        }
        let source = path.with_extension("").with_extension("");
        let eligible =
            |store: &ReviewStore| store.data().threads.iter().all(|t| resolved && t.resolved);
        if !eligible(&ReviewStore::load(&source)?) {
            continue;
        }
        if !dry_run {
            let removed = ReviewStore::transaction(&source, |store| {
                if !path.try_exists()? || !eligible(store) {
                    return Ok(false);
                }
                std::fs::remove_file(path)?;
                Ok(true)
            })?;
            if !removed {
                continue;
            }
            // A copied sidecar may have no companion lock until this transaction.
            let lock = path.with_extension("json.lock");
            if candidates.binary_search(&lock).is_err() {
                ReviewStore::clean_orphan_lock(&lock, false)?;
            }
        }
        paths.push(path.clone());
    }
    Ok(if dry_run {
        json!({"would_remove": paths})
    } else {
        json!({"removed": paths})
    })
}

/// Execute already separated `hx review ...` arguments and return JSON.
pub fn execute(args: impl Iterator<Item = String>) -> Result<Value> {
    execute_command(Arguments::parse(args)?.context("Expected a review command")?)
}

fn execute_command(args: Arguments) -> Result<Value> {
    match args.command.as_str() {
        "start" => {
            let (text, encoding) = source_text(&args)?;
            let session = snapshot(&args, &text, encoding)?;
            ReviewStore::transaction(&args.source, |store| {
                let id = store.select(session);
                Ok(json!({ "source": args.source, "review": store.session(&id) }))
            })
        }
        "status" => status(&args),
        "clean" => clean(&args),
        "list" => list(&args),
        "add" => add(&args),
        "reply" | "edit" | "resolve" | "reopen" | "remove" => {
            let body = matches!(args.command.as_str(), "reply" | "edit")
                .then(|| args.body())
                .transpose()?;
            ReviewStore::transaction(&args.source, |store| match args.command.as_str() {
                "reply" => {
                    let thread = args.number("thread")?;
                    let id = store.reply(thread, args.author(), body.unwrap())?;
                    Ok(json!({ "message_id": id, "thread": store.thread(thread) }))
                }
                "edit" => {
                    let id = args.number("message")?;
                    ensure!(
                        store.set_text(id, body.unwrap()),
                        "Unknown review message {id}"
                    );
                    Ok(json!({ "thread": store.message_thread(id) }))
                }
                "resolve" | "reopen" => {
                    let id = args.number("thread")?;
                    store.resolve(id, args.command == "resolve")?;
                    Ok(json!({ "thread": store.thread(id) }))
                }
                "remove" => {
                    let id = args.number("message")?;
                    store.remove(id)?;
                    Ok(json!({ "removed_message": id }))
                }
                _ => unreachable!(),
            })
        }
        _ => unreachable!(),
    }
}

pub fn run(args: Vec<String>) -> Result<i32> {
    let result =
        Arguments::parse(args.into_iter()).and_then(|args| args.map(execute_command).transpose());
    match result {
        Ok(None) => {
            print!("{HELP}");
            Ok(0)
        }
        Ok(Some(value)) => {
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(0)
        }
        Err(error) => {
            eprintln!("{}", json!({ "error": format!("{error:#}") }));
            Ok(1)
        }
    }
}

#[cfg(all(test, feature = "git"))]
mod tests;
