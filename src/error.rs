use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{context}: {source}")]
    Io { context: String, source: std::io::Error },
    #[error("{0} is not on the data volume, so dsk does not index it")]
    NotIndexed(PathBuf),
    #[error("{0} is not in the index (it may have just been deleted)")]
    NotFound(String),
    #[error("could not start watching for changes (FSEvents refused the stream)")]
    Watch,
    #[error("saved index is unusable: {0}")]
    BadIndex(&'static str),
    #[error("no recorded agent session, or more than one, matches {0}; `dsk agents` lists them")]
    NoSession(String),
    #[error("this command runs in a sandbox that blocks dsk's background process; run dsk outside the sandbox")]
    Sandboxed,
    #[error("{0}")]
    Usage(String),
    #[error("daemon: {0}")]
    Daemon(String),
    #[error("bad message: {0}")]
    Protocol(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

pub trait Context<T> {
    fn context(self, context: impl Into<String>) -> Result<T>;
}

impl<T> Context<T> for std::io::Result<T> {
    fn context(self, context: impl Into<String>) -> Result<T> {
        self.map_err(|source| Error::Io { context: context.into(), source })
    }
}
