use std::{path::Path, process::Command};

use super::*;

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_AUTHOR_NAME", "review-test")
        .env("GIT_AUTHOR_EMAIL", "review@example.com")
        .env("GIT_COMMITTER_NAME", "review-test")
        .env("GIT_COMMITTER_EMAIL", "review@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn run(source: &Path, command: &str, options: &[&str]) -> Result<Value> {
    execute(
        [command.to_owned(), source.to_str().unwrap().to_owned()]
            .into_iter()
            .chain(options.iter().map(|arg| (*arg).to_owned())),
    )
}

#[test]
fn help_is_recognized_only_in_command_and_option_positions() -> Result<()> {
    let parse = |args: &[&str]| Arguments::parse(args.iter().map(|arg| (*arg).to_owned()));
    assert!(parse(&["--help"])?.is_none());
    assert!(parse(&["list", "help", "--help"])?.is_none());
    for body in ["help", "--help", "-h"] {
        let args = parse(&["reply", "help", "--thread", "1", "--body", body])?.unwrap();
        assert_eq!(args.source.file_name().unwrap(), "help");
        assert_eq!(args.body()?, body);
    }
    Ok(())
}

#[test]
fn agent_review_preserves_pr_snapshots_scopes_threads_and_reports_outdated_code() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let repo = directory.path();
    let source = repo.join("source.rs");
    git(repo, &["init", "-b", "main"]);
    std::fs::write(&source, "common\nlet café = old;\n")?;
    git(repo, &["add", "source.rs"]);
    git(repo, &["commit", "-m", "common"]);
    let merge_base = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["branch", "feature"]);
    std::fs::write(&source, "main-only\nlet café = old;\n")?;
    git(repo, &["commit", "-am", "target moved"]);
    let target_commit = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["checkout", "feature"]);
    let reviewed = "common\nlet café = new;\n";
    std::fs::write(&source, reviewed)?;
    git(repo, &["commit", "-am", "feature"]);
    let head_commit = git(repo, &["rev-parse", "HEAD"]);
    let pr = "https://github.com/example/repository/pull/42";
    let started = run(&source, "start", &["--target", "main", "--pr", pr])?;
    let review_id = started["review"]["id"].as_str().unwrap();
    let snapshot = &started["review"]["snapshot"];
    assert_eq!(snapshot["target_commit"], target_commit);
    assert_eq!(snapshot["base_commit"], merge_base);
    assert_eq!(snapshot["head_commit"], head_commit);
    assert_eq!(started["review"]["pr"], pr);
    assert_ne!(target_commit, merge_base);
    assert!(run(
        &source,
        "add",
        &[
            "--line",
            "2",
            "--quote",
            "wrong code",
            "--body",
            "bad anchor"
        ]
    )
    .is_err());
    let finding = run(
        &source,
        "add",
        &[
            "--line",
            "2",
            "--start-column",
            "5",
            "--end-column",
            "9",
            "--quote",
            "café",
            "--author",
            "codex",
            "--body",
            "Why rename this?",
        ],
    )?;
    assert_eq!(finding["thread"]["anchor"]["quote"], "café");
    assert_eq!(finding["thread"]["messages"][0]["author"], "codex");
    run(
        &source,
        "reply",
        &[
            "--thread",
            "1",
            "--author",
            "developer",
            "--body",
            "For consistency.\nSee the caller.",
        ],
    )?;
    // Unchanged context is visible on the current side only.
    assert!(run(
        &source,
        "add",
        &["--side", "base", "--line", "1", "--body", "context"]
    )
    .unwrap_err()
    .to_string()
    .contains("removed or replaced"));
    let removed = run(
        &source,
        "add",
        &[
            "--side",
            "base",
            "--line",
            "2",
            "--quote",
            "old",
            "--body",
            "Old text note",
        ],
    )?;
    assert_eq!(removed["thread"]["anchor"]["quote"], "let café = old;\n");
    run(&source, "resolve", &["--thread", "1"])?;
    assert_eq!(
        run(&source, "list", &[])?["threads"][0]["status"],
        "resolved"
    );
    run(&source, "reopen", &["--thread", "1"])?;
    let local = run(&source, "start", &["--target", "HEAD"])?;
    assert_ne!(local["review"]["id"], review_id);
    run(&source, "add", &["--line", "1", "--body", "Local note"])?;
    assert_eq!(
        run(&source, "list", &[])?["threads"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let first = run(&source, "list", &["--review", review_id])?;
    assert_eq!(first["threads"].as_array().unwrap().len(), 2);
    assert_eq!(
        first["threads"][0]["thread"]["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let original_anchor = first["threads"][0]["thread"]["original_anchor"].clone();

    std::fs::write(&source, format!("inserted\n{reviewed}"))?;
    git(repo, &["commit", "-am", "new head"]);
    assert!(run(
        &source,
        "add",
        &[
            "--review",
            review_id,
            "--line",
            "3",
            "--body",
            "stale finding"
        ]
    )
    .is_err());
    let shifted = run(&source, "list", &["--review", review_id])?;
    assert_eq!(shifted["threads"][0]["status"], "open");
    assert_eq!(shifted["threads"][0]["relocated"], true);
    assert_eq!(shifted["threads"][0]["location"]["start_line"], 3);
    let refreshed = run(&source, "start", &["--target", "main", "--pr", pr])?;
    assert_eq!(refreshed["review"]["id"], review_id);
    let refreshed = run(&source, "list", &[])?;
    assert_eq!(
        refreshed["threads"][0]["thread"]["snapshot"]["head_commit"],
        head_commit
    );
    assert_eq!(
        refreshed["threads"][0]["thread"]["original_anchor"],
        original_anchor
    );
    std::fs::write(&source, "inserted\ncommon\nlet tea = new;\n")?;
    assert_eq!(
        run(&source, "list", &[])?["threads"][0]["status"],
        "outdated"
    );
    assert_eq!(
        run(&source, "list", &["--all"])?["threads"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        std::fs::read_to_string(&source)?,
        "inserted\ncommon\nlet tea = new;\n"
    );
    std::fs::write(&source, "common\nlet café = old;\n")?;
    let restored = run(&source, "list", &["--review", review_id])?;
    assert_eq!(restored["threads"][1]["status"], "outside_diff");
    Ok(())
}

#[test]
fn deleted_files_can_be_reviewed_and_pr_identity_survives_branch_renames() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let repo = directory.path();
    let source = repo.join("deleted.rs");
    git(repo, &["init", "-b", "main"]);
    std::fs::write(&source, "let removed = true;\n")?;
    git(repo, &["add", "deleted.rs"]);
    git(repo, &["commit", "-m", "base"]);
    git(repo, &["checkout", "-b", "feature"]);
    std::fs::remove_file(&source)?;
    git(repo, &["commit", "-am", "delete file"]);
    let pr = "https://github.com/example/repository/pull/7";
    let started = run(&source, "start", &["--target", "main", "--pr", pr])?;
    let finding = run(
        &source,
        "add",
        &[
            "--side",
            "base",
            "--line",
            "1",
            "--body",
            "Is deleting this intended?",
        ],
    )?;
    assert_eq!(
        finding["thread"]["anchor"]["quote"],
        "let removed = true;\n"
    );
    git(repo, &["branch", "-m", "renamed-feature"]);
    let renamed = run(&source, "start", &["--target", "main", "--pr", pr])?;
    assert_eq!(renamed["review"]["id"], started["review"]["id"]);
    assert_eq!(renamed["review"]["branch"], "renamed-feature");
    assert_eq!(
        run(&source, "list", &[])?["threads"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(!source.exists(), "review recreated a deleted source file");
    Ok(())
}

#[test]
fn large_selections_keep_the_full_range_with_a_small_anchor_excerpt() {
    let text = Rope::from_str(&format!(
        "begin\n{}end\n",
        "long selected row\n".repeat(10_000)
    ));
    let anchor = CommentAnchor::new(
        CommentSide::Current,
        None,
        text.slice(..),
        0..text.len_chars(),
    );
    assert_eq!(anchor.locate(text.slice(..)), Some(0..text.len_chars()));
    assert!(anchor.quote.len() < 4096);
    let shifted = Rope::from_str(&format!("prologue\n{text}"));
    assert_eq!(
        anchor.locate(shifted.slice(..)),
        Some(9..9 + text.len_chars())
    );
}

#[test]
fn concurrent_agent_transactions_preserve_all_messages_and_ids() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.rs");
    std::fs::write(&source, "source\n").unwrap();
    let review = ReviewSession::new(
        "main".into(),
        Some("feature".into()),
        None,
        ReviewSnapshot::default(),
    );
    let review_id = review.id.clone();
    ReviewStore::transaction(&source, |store| {
        store.select(review);
        Ok(())
    })
    .unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    std::thread::scope(|scope| {
        for agent in 0..8 {
            let barrier = barrier.clone();
            let source = &source;
            let review_id = &review_id;
            scope.spawn(move || {
                barrier.wait();
                ReviewStore::transaction(source, |store| {
                    store.add(
                        review_id,
                        CommentAnchor::new(
                            CommentSide::Current,
                            None,
                            Rope::from_str("source\n").slice(..),
                            0..6,
                        ),
                        format!("agent-{agent}"),
                        "finding".into(),
                    )?;
                    Ok(())
                })
                .unwrap();
            });
        }
    });
    let store = ReviewStore::load(&source).unwrap();
    assert_eq!(store.data().threads.len(), 8);
    let ids: std::collections::HashSet<_> = store
        .data()
        .threads
        .iter()
        .map(|thread| thread.id)
        .collect();
    assert_eq!(ids.len(), 8);
    assert_eq!(std::fs::read_to_string(&source).unwrap(), "source\n");
}

#[test]
fn changed_or_ambiguous_code_does_not_acquire_an_unrelated_comment() {
    let text = Rope::from_str("prefix\nselected\nsuffix\n");
    let anchor = CommentAnchor::new(CommentSide::Current, None, text.slice(..), 7..15);
    assert_eq!(
        anchor.locate(Rope::from_str("new\nprefix\nselected\nsuffix\n").slice(..)),
        Some(11..19)
    );
    assert!(anchor
        .locate(Rope::from_str("prefix\nmodified\nsuffix\n").slice(..))
        .is_none());
    let duplicated = Rope::from_str("prefix\nselected\nsuffix\nprefix\nselected\nsuffix\n");
    assert!(anchor.locate(duplicated.slice(..)).is_none());

    let original = Rope::from_str("first()\nreturn None\nfinish()\n");
    let anchor = CommentAnchor::new(CommentSide::Current, None, original.slice(..), 8..19);
    let different_function = Rope::from_str("other()\nreturn None\notherend()\n");
    assert!(anchor.locate(different_function.slice(..)).is_none());
}

#[test]
fn explicit_reviews_survive_last_removal_and_keep_monotonic_ids() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let review = |name: &str| {
        ReviewSession::new(
            name.into(),
            Some("main".into()),
            None,
            ReviewSnapshot::default(),
        )
    };
    let text = Rope::from("note");
    let anchor = CommentAnchor::new(CommentSide::Current, None, text.slice(..), 0..4);
    let (a, b, first) = ReviewStore::transaction(&path, |store| {
        let a = store.select(review("A"));
        let b = store.select(review("B"));
        let id = store.add(&a, anchor.clone(), "reviewer".into(), "first".into())?;
        store.remove(id)?;
        Ok((a, b, id))
    })
    .unwrap();
    ReviewStore::transaction(&path, |store| {
        assert_eq!(store.active().unwrap().id, b);
        assert!(store.session(&a).is_some());
        assert!(store.add(&b, anchor, "reviewer".into(), "second".into())? > first);
        Ok(())
    })
    .unwrap();
}

#[test]
fn migrated_thread_uses_the_same_branch_identity_on_repeated_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    std::fs::write(anchor::sidecar_path(&path), br#"{"version":1,"comments":[{"id":1,"anchor":{"side":"current","range":{"start":0,"end":1},"quote":"x","prefix":"","suffix":""},"text":"legacy"}]}"#).unwrap();
    let session = ReviewSession::new(
        "HEAD".into(),
        Some("main".into()),
        None,
        ReviewSnapshot {
            head_commit: Some("a".repeat(40)),
            ..Default::default()
        },
    );
    let legacy_id =
        ReviewStore::transaction(&path, |store| Ok(store.active().unwrap().id.clone())).unwrap();
    for _ in 0..2 {
        ReviewStore::transaction(&path, |store| {
            let id = store.select(session.clone());
            assert_eq!(store.thread(1).unwrap().review_id, id);
            assert_eq!(id, session.id);
            assert_eq!(store.session(&legacy_id).unwrap().id, id);
            assert_eq!(store.data().reviews.len(), 1);
            Ok(())
        })
        .unwrap();
    }
    ReviewStore::transaction(&path, |store| {
        let other = ReviewSession::new(
            "HEAD".into(),
            Some("other".into()),
            None,
            session.snapshot.clone(),
        );
        store.select(other);
        assert_ne!(store.active().unwrap().id, session.id);
        let anchor = store.thread(1).unwrap().anchor.clone();
        let message = store.add(&legacy_id, anchor, "agent".into(), "checked".into())?;
        assert_eq!(store.thread(message).unwrap().review_id, session.id);
        Ok(())
    })
    .unwrap();
}

#[test]
fn highly_repetitive_changed_selections_can_remain_detached() {
    let block = format!("{}z", "a".repeat(8192));
    let original = Rope::from(format!("{}{block}b", "a".repeat(40)));
    let anchor = CommentAnchor::new(
        CommentSide::Current,
        None,
        original.slice(..),
        40..40 + block.len(),
    );
    let shifted = Rope::from(format!("{}{original}", "a".repeat(32768)));
    assert!(anchor.locate(shifted.slice(..)).is_none());
}

#[test]
fn base_hash_and_missing_blob_are_reported_independently_of_head() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path();
    let source = repo.join("file");
    git(repo, &["init", "-b", "main"]);
    std::fs::write(&source, "old\n")?;
    git(repo, &["add", "file"]);
    git(repo, &["commit", "-m", "base"]);
    std::fs::write(&source, "new\n")?;
    let review = run(&source, "start", &[])?;
    let id = review["review"]["id"].as_str().unwrap();
    let sidecar = anchor::sidecar_path(&source);
    let mut data: Value = serde_json::from_slice(&std::fs::read(&sidecar)?)?;
    let add_base = || {
        run(
            &source,
            "add",
            &["--side", "base", "--line", "1", "--body", "old"],
        )
    };
    data["reviews"][0]["snapshot"]["base_content_hash"] = json!("wrong");
    std::fs::write(&sidecar, serde_json::to_vec(&data)?)?;
    assert!(add_base()
        .unwrap_err()
        .to_string()
        .contains("re-run hx review start"));
    data["reviews"][0]["snapshot"]
        .as_object_mut()
        .unwrap()
        .remove("base_content_hash");
    std::fs::write(&sidecar, serde_json::to_vec(&data)?)?;
    add_base()?;

    let blob = git(repo, &["rev-parse", "HEAD:file"]);
    std::fs::remove_file(repo.join(".git/objects").join(&blob[..2]).join(&blob[2..]))?;
    let head = git(repo, &["rev-parse", "HEAD"]);
    run(
        &source,
        "add",
        &["--expected-head", &head, "--line", "1", "--body", "new"],
    )?;
    let list = run(&source, "list", &[])?;
    assert_eq!(list["threads"][0]["status"], "base_unavailable");
    assert_eq!(list["threads"][1]["status"], "open");
    assert!(!list["base_errors"][id].as_str().unwrap().is_empty());
    run(&source, "resolve", &["--thread", "1"])?;
    assert_eq!(
        run(&source, "list", &[])?["threads"][0]["status"],
        "resolved"
    );
    Ok(())
}

#[test]
fn directory_commands_count_threads_and_clean_only_eligible_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path();
    let args = Arguments::parse(["clean", "--dry-run"].map(String::from).into_iter())?.unwrap();
    assert_eq!(args.source, helix_stdx::path::canonicalize("."));
    assert!(Arguments::parse(["status"].map(String::from).into_iter())?
        .unwrap()
        .source
        .is_dir());
    assert!(run(repo, "list", &[]).is_err());
    git(repo, &["init", "-b", "main"]);
    git(repo, &["commit", "--allow-empty", "-m", "initial"]);
    std::fs::create_dir(repo.join("nested"))?;
    std::fs::create_dir(repo.join("target"))?;
    for ignored in ["target", ".git"] {
        std::fs::write(repo.join(ignored).join("bad.review.json"), "invalid")?;
    }
    for name in ["empty", "open", "nested/done"] {
        let source = repo.join(name);
        std::fs::write(&source, "line\n")?;
        run(&source, "start", &[])?;
        if name != "empty" {
            run(&source, "add", &["--line", "1", "--body", "note"])?;
        }
        if name == "nested/done" {
            run(&source, "resolve", &["--thread", "1"])?;
        }
    }
    let orphan = repo.join("nested/orphan.review.json.lock");
    std::fs::write(&orphan, "")?;
    let status = run(repo, "status", &["--all"])?;
    assert_eq!(
        status["totals"],
        json!({
            "file_count": 3, "review_count": 3, "thread_count": 2, "open_threads": 1, "resolved_threads": 1
        })
    );
    assert_eq!(status["files"][0]["source"], json!(repo.join("empty")));
    assert_eq!(status["files"][0]["review_count"], 1);
    assert_eq!(status["files"][0]["thread_count"], 0);
    let preview = run(repo, "clean", &["--dry-run"])?;
    assert!(orphan.exists());
    assert!(anchor::sidecar_path(&repo.join("empty")).exists());
    assert_eq!(preview["would_remove"], run(repo, "clean", &[])?["removed"]);
    assert!(!orphan.exists());
    assert!(!anchor::sidecar_path(&repo.join("empty")).exists());
    assert!(anchor::sidecar_path(&repo.join("nested/done")).exists());
    let preview = run(repo, "clean", &["--resolved", "--dry-run"])?;
    assert_eq!(
        preview["would_remove"],
        run(repo, "clean", &["--resolved"])?["removed"]
    );
    assert!(!anchor::sidecar_path(&repo.join("nested/done")).exists());
    assert!(anchor::sidecar_path(&repo.join("open")).exists());
    assert_eq!(run(repo, "status", &[])?["totals"]["file_count"], 1);
    Ok(())
}

#[test]
fn list_distinguishes_frequent_quotes_ambiguity_and_exhaustion() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path();
    let source = repo.join("source");
    git(repo, &["init", "-b", "main"]);
    let line = "unique prefix Q unique suffix\n";
    std::fs::write(&source, line)?;
    git(repo, &["add", "source"]);
    git(repo, &["commit", "-m", "base"]);
    run(&source, "start", &[])?;
    run(
        &source,
        "add",
        &[
            "--line",
            "1",
            "--start-column",
            "15",
            "--end-column",
            "16",
            "--body",
            "note",
        ],
    )?;
    let noise = "Q\n".repeat(5000);
    std::fs::write(&source, format!("{noise}{line}"))?;
    let listed = run(&source, "list", &[])?;
    assert_eq!(listed["threads"][0]["status"], "open");
    assert_eq!(listed["threads"][0]["location"]["start_line"], 5001);
    std::fs::write(&source, format!("{noise}{line}{line}"))?;
    assert_eq!(
        run(&source, "list", &[])?["threads"][0]["status"],
        "outdated"
    );

    // Many candidates pass the prefix check but fail the full selection hash.
    let long = repo.join("long");
    let original = format!("{}z", "a".repeat(8192));
    std::fs::write(&long, &original)?;
    run(&long, "start", &[])?;
    run(
        &long,
        "add",
        &[
            "--line",
            "1",
            "--start-column",
            "41",
            "--body",
            "long range",
        ],
    )?;
    std::fs::write(&long, format!("{}{original}", "a".repeat(8192)))?;
    assert_eq!(
        run(&long, "list", &[])?["threads"][0]["status"],
        "search_exhausted"
    );
    Ok(())
}
