use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Untracked,
    Added,
    Modified,
    Conflict,
    Deleted,
    Renamed { from: PathBuf },
}

impl ChangeKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Untracked => "untracked",
            Self::Added => "added",
            Self::Modified => "modified",
            Self::Conflict => "conflict",
            Self::Deleted => "deleted",
            Self::Renamed { .. } => "renamed",
        }
    }

    pub fn renamed_from(&self) -> Option<&Path> {
        match self {
            Self::Renamed { from } => Some(from),
            _ => None,
        }
    }
}

/// Both comparisons for a path, with its current worktree name.
#[derive(Debug)]
pub struct FileChange {
    pub(crate) path: PathBuf,
    pub staged: Option<ChangeKind>,
    pub unstaged: Option<ChangeKind>,
}

impl FileChange {
    pub fn path(&self) -> &Path {
        &self.path
    }
}
