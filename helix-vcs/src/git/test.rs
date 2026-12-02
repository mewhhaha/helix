use std::{fs::File, io::Write, path::Path, process::Command};

use tempfile::TempDir;

use crate::git;

fn exec_git_cmd(args: &str, git_dir: &Path) {
    let res = Command::new("git")
        .arg("-C")
        .arg(git_dir) // execute the git command in this directory
        .args(args.split_whitespace())
        .env_remove("GIT_DIR")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .env("GIT_TERMINAL_PROMPT", "false")
        .env("GIT_AUTHOR_DATE", "2000-01-01 00:00:00 +0000")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_AUTHOR_NAME", "author")
        .env("GIT_COMMITTER_DATE", "2000-01-02 00:00:00 +0000")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .env("GIT_COMMITTER_NAME", "committer")
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_CONFIG_KEY_1", "init.defaultBranch")
        .env("GIT_CONFIG_VALUE_1", "main")
        .output()
        .unwrap_or_else(|_| panic!("`git {args}` failed"));
    if !res.status.success() {
        println!("{}", String::from_utf8_lossy(&res.stdout));
        eprintln!("{}", String::from_utf8_lossy(&res.stderr));
        panic!("`git {args}` failed (see output above)")
    }
}

fn create_commit(repo: &Path, add_modified: bool) {
    if add_modified {
        exec_git_cmd("add -A", repo);
    }
    exec_git_cmd("commit -m message", repo);
}

fn empty_git_repo() -> TempDir {
    let tmp = tempfile::tempdir().expect("create temp dir for git testing");
    exec_git_cmd("init", tmp.path());
    exec_git_cmd("config user.email test@helix.org", tmp.path());
    exec_git_cmd("config user.name helix-test", tmp.path());
    tmp
}

#[test]
fn missing_file() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    File::create(&file).unwrap().write_all(b"foo").unwrap();

    assert!(git::get_diff_base(&file, true).is_err());
}

#[test]
fn unmodified_file() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    let contents = b"foo".as_slice();
    File::create(&file).unwrap().write_all(contents).unwrap();
    create_commit(temp_git.path(), true);
    assert_eq!(
        git::get_diff_base(&file, true).unwrap(),
        Vec::from(contents)
    );
}

#[test]
fn modified_file() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    let contents = b"foo".as_slice();
    File::create(&file).unwrap().write_all(contents).unwrap();
    create_commit(temp_git.path(), true);
    File::create(&file).unwrap().write_all(b"bar").unwrap();

    assert_eq!(
        git::get_diff_base(&file, true).unwrap(),
        Vec::from(contents)
    );
}

#[test]
fn review_base_uses_merge_base_for_diverged_branches_and_supports_git_revisions() {
    let repo = empty_git_repo();
    let file = repo.path().join("file.txt");
    std::fs::write(&file, b"shared baseline\n").unwrap();
    create_commit(repo.path(), true);
    exec_git_cmd("tag fork-point", repo.path());
    exec_git_cmd("checkout -b feature", repo.path());
    std::fs::write(&file, b"branch change\n").unwrap();
    create_commit(repo.path(), true);
    let added = repo.path().join("added.txt");
    std::fs::write(&added, b"new on feature\n").unwrap();
    create_commit(repo.path(), true);
    exec_git_cmd("checkout main", repo.path());
    std::fs::write(&file, b"changed only on main\n").unwrap();
    create_commit(repo.path(), true);
    exec_git_cmd("update-ref refs/remotes/origin/main main", repo.path());
    exec_git_cmd("checkout feature", repo.path());
    std::fs::write(&file, b"unsaved working change\n").unwrap();
    let mut controller = helix_event::TaskController::new();
    let cancel = controller.restart();
    let base = git::get_review_base(&file, "main", true, &cancel).unwrap();
    assert_eq!(base.bytes, b"shared baseline\n");
    assert_eq!(
        git::get_review_base(&file, "origin/main", true, &cancel)
            .unwrap()
            .revision
            .base_commit,
        base.revision.base_commit
    );
    assert_eq!(
        git::get_review_base(&file, "fork-point", true, &cancel)
            .unwrap()
            .revision
            .base_commit,
        base.revision.base_commit
    );
    for reference in ["HEAD", "HEAD~1"] {
        assert_eq!(
            git::get_review_base(&file, reference, true, &cancel)
                .unwrap()
                .bytes,
            b"branch change\n"
        );
    }
    assert!(git::get_review_base(&added, "main", true, &cancel)
        .unwrap()
        .bytes
        .is_empty());
    let error = git::get_review_base(&file, "missing-branch", true, &cancel)
        .err()
        .unwrap();
    assert!(error.to_string().contains("Cannot resolve Git revision"));
    exec_git_cmd("checkout --orphan unrelated", repo.path());
    create_commit(repo.path(), true);
    exec_git_cmd("checkout feature", repo.path());
    let error = git::get_review_base(&file, "unrelated", true, &cancel)
        .err()
        .unwrap();
    assert!(error.to_string().contains("No common ancestor"));
    controller.cancel();
    assert!(
        git::get_review_base(&repo.path().join("missing/file.txt"), "main", true, &cancel).is_err()
    );
}

#[test]
fn combined_vcs_preparation_keeps_committed_baseline_and_head_for_untracked_files() {
    let repo = empty_git_repo();
    let tracked = repo.path().join("tracked.txt");
    std::fs::write(&tracked, b"committed\n").unwrap();
    create_commit(repo.path(), true);
    std::fs::write(&tracked, b"modified buffer on disk\n").unwrap();
    let mut controller = helix_event::TaskController::new();
    let cancel = controller.restart();
    let prepared = git::prepare_vcs(&tracked, true, &cancel).unwrap();
    assert_eq!(
        prepared.diff_base.as_deref(),
        Some(b"committed\n".as_slice())
    );
    assert_eq!(prepared.head.unwrap().load().as_ref().as_ref(), "main");

    let untracked = repo.path().join("untracked.txt");
    std::fs::write(&untracked, b"not committed\n").unwrap();
    let prepared = git::prepare_vcs(&untracked, true, &cancel).unwrap();
    assert!(prepared.diff_base.is_none());
    assert_eq!(prepared.head.unwrap().load().as_ref().as_ref(), "main");

    controller.cancel();
    // Canceled requests must stop before repository or path discovery.
    assert!(git::prepare_vcs(
        &repo.path().join("missing/subdirectory/file"),
        true,
        &cancel
    )
    .is_err());
}

/// Test that `get_file_head` does not return content for a directory.
/// This is important to correctly cover cases where a directory is removed and replaced by a file.
/// If the contents of the directory object were returned a diff between a path and the directory children would be produced.
#[test]
fn directory() {
    let temp_git = empty_git_repo();
    let dir = temp_git.path().join("file.txt");
    std::fs::create_dir(&dir).expect("");
    let file = dir.join("file.txt");
    let contents = b"foo".as_slice();
    File::create(file).unwrap().write_all(contents).unwrap();

    create_commit(temp_git.path(), true);

    std::fs::remove_dir_all(&dir).unwrap();
    File::create(&dir).unwrap().write_all(b"bar").unwrap();
    assert!(git::get_diff_base(&dir, true).is_err());
}

/// Test that `get_diff_base` resolves symlinks so that the same diff base is
/// used as the target file.
///
/// This is important to correctly cover cases where a symlink is removed and
/// replaced by a file. If the contents of the symlink object were returned
/// a diff between a literal file path and the actual file content would be
/// produced (bad ui).
#[cfg(any(unix, windows))]
#[test]
fn symlink() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(not(unix))]
    use std::os::windows::fs::symlink_file as symlink;

    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    let contents = Vec::from(b"foo");
    File::create(&file).unwrap().write_all(&contents).unwrap();
    let file_link = temp_git.path().join("file_link.txt");

    symlink("file.txt", &file_link).unwrap();
    create_commit(temp_git.path(), true);

    assert_eq!(git::get_diff_base(&file_link, true).unwrap(), contents);
    assert_eq!(git::get_diff_base(&file, true).unwrap(), contents);
}

/// Test that `get_diff_base` returns content when the file is a symlink to
/// another file that is in a git repo, but the symlink itself is not.
#[cfg(any(unix, windows))]
#[test]
fn symlink_to_git_repo() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(not(unix))]
    use std::os::windows::fs::symlink_file as symlink;

    let temp_dir = tempfile::tempdir().expect("create temp dir");
    let temp_git = empty_git_repo();

    let file = temp_git.path().join("file.txt");
    let contents = Vec::from(b"foo");
    File::create(&file).unwrap().write_all(&contents).unwrap();
    create_commit(temp_git.path(), true);

    let file_link = temp_dir.path().join("file_link.txt");
    symlink(&file, &file_link).unwrap();

    assert_eq!(git::get_diff_base(&file_link, true).unwrap(), contents);
    assert_eq!(git::get_diff_base(&file, true).unwrap(), contents);
}

#[test]
fn canceled_status_stops_before_repository_discovery_or_callbacks() {
    use std::sync::{atomic::AtomicBool, Arc};
    let interrupt = Arc::new(AtomicBool::new(true));
    let directory = tempfile::tempdir().unwrap();
    git::for_each_changed_file(
        &directory.path().join("missing/path"),
        false,
        interrupt,
        |_| {
            panic!("canceled status produced a callback before discovery");
        },
    )
    .unwrap();
}

#[test]
fn status_combines_index_and_worktree_changes() {
    use std::{cell::RefCell, collections::BTreeMap};
    let repo = empty_git_repo();
    let dir = repo.path();
    for file in [
        "staged",
        "unstaged",
        "partial",
        "deleted",
        "original",
        "before-edit",
    ] {
        std::fs::write(dir.join(file), file).unwrap();
    }
    create_commit(dir, true);
    for file in ["staged", "partial", "added"] {
        std::fs::write(dir.join(file), "index version").unwrap();
    }
    exec_git_cmd("add staged partial added", dir);
    exec_git_cmd("rm deleted", dir);
    exec_git_cmd("mv original renamed", dir);
    exec_git_cmd("mv before-edit renamed-and-edited", dir);
    for file in ["unstaged", "partial", "untracked", "renamed-and-edited"] {
        std::fs::write(dir.join(file), "worktree version").unwrap();
    }

    let changes = RefCell::new(BTreeMap::new());
    git::for_each_changed_file(dir, true, Default::default(), |item| {
        let item = item.unwrap();
        let name = item
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        if name == "renamed" {
            assert_eq!(
                item.staged
                    .as_ref()
                    .unwrap()
                    .renamed_from()
                    .unwrap()
                    .file_name()
                    .unwrap(),
                "original"
            );
        }
        let statuses = (
            item.staged.map(|s| s.label()),
            item.unstaged.map(|s| s.label()),
        );
        assert!(changes.borrow_mut().insert(name, statuses).is_none());
        true
    })
    .unwrap();
    let changes = changes.into_inner();
    assert_eq!(changes.len(), 8);
    for (name, staged, unstaged) in [
        ("added", Some("added"), None),
        ("staged", Some("modified"), None),
        ("unstaged", None, Some("modified")),
        ("partial", Some("modified"), Some("modified")),
        ("deleted", Some("deleted"), None),
        ("renamed", Some("renamed"), None),
        ("renamed-and-edited", Some("renamed"), Some("modified")),
        ("untracked", None, Some("untracked")),
    ] {
        assert_eq!(changes[name], (staged, unstaged), "{name}");
    }
}
