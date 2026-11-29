use std::hash::{Hash, Hasher};
use std::io;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Failure {
    pub path: Option<Named>,
    pub cause: Cause,
}

impl Failure {
    pub fn typed(input: &str, cause: Cause) -> Self {
        Failure {
            path: Some(Named::Typed(input.to_owned())),
            cause,
        }
    }

    pub fn found(path: impl AsRef<[u8]>, cause: Cause) -> Self {
        Failure {
            path: Some(Named::Found(path.as_ref().to_vec())),
            cause,
        }
    }

    pub fn ignore_file(path: impl AsRef<[u8]>, cause: Cause) -> Self {
        Failure {
            path: Some(Named::IgnoreFile(path.as_ref().to_vec())),
            cause,
        }
    }

    pub fn root(root: &str, cause: Cause) -> Self {
        Failure {
            path: Some(Named::Root(root.to_owned())),
            cause,
        }
    }

    pub fn bare(cause: Cause) -> Self {
        Failure { path: None, cause }
    }
}

impl From<Cause> for Failure {
    fn from(cause: Cause) -> Self {
        Failure::bare(cause)
    }
}

impl From<GitFailure> for Failure {
    fn from(failure: GitFailure) -> Self {
        Failure::bare(failure.into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Named {
    Typed(String),
    Found(Vec<u8>),
    IgnoreFile(Vec<u8>),
    Root(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Cause {
    Missing(OsError),
    Unsupported,
    NotRegular,
    NameNotUtf8,
    Unreadable(OsError),
    Unresolved {
        at: String,
        error: OsError,
    },
    UnreadByGit(String),
    Git(GitFailure),
    Reply(GitReply),
    NoGit(Listing),
    NoRepository,
    TextUnread(OsError),
    TextNotUtf8,
    Raced,
    Unwritten {
        error: OsError,
        truncation: Truncation,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Truncation {
    NotBegun,
    Restored,
    Unrestored,
}

impl From<GitFailure> for Cause {
    fn from(failure: GitFailure) -> Self {
        Cause::Git(failure)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GitFailure {
    pub subcommand: String,
    pub dir: String,
    pub result: GitResult,
}

impl GitFailure {
    pub fn broke(&self) -> bool {
        matches!(self.result, GitResult::Broke(_))
    }

    pub fn usage(&self) -> bool {
        matches!(
            self.result,
            GitResult::Exited {
                code: USAGE_EXIT,
                ..
            }
        )
    }
}

const USAGE_EXIT: i32 = 129;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GitResult {
    Broke(OsError),
    Exited { code: i32, said: Option<String> },
    Killed { signal: i32, said: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GitReply {
    DiffSections,
    BlobUnread(String),
    AttrSourceUnsupported(GitFailure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Listing {
    Changed,
    Staged,
}

#[derive(Clone, Debug)]
pub struct OsError(Arc<io::Error>);

impl OsError {
    #[cfg(test)]
    pub fn os(code: i32) -> Self {
        OsError(Arc::new(io::Error::from_raw_os_error(code)))
    }

    pub fn error(&self) -> &io::Error {
        &self.0
    }

    fn identity(&self) -> (Option<i32>, io::ErrorKind, Option<String>) {
        let text = self.0.raw_os_error().is_none().then(|| self.0.to_string());
        (self.0.raw_os_error(), self.0.kind(), text)
    }
}

impl From<io::Error> for OsError {
    fn from(error: io::Error) -> Self {
        OsError(Arc::new(error))
    }
}

impl PartialEq for OsError {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }
}

impl Eq for OsError {}

impl Hash for OsError {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.identity().hash(state);
    }
}
