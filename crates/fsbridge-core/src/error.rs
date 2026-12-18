use fsbridge_block::BlockError;

#[derive(Debug, thiserror::Error)]
pub enum FsError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("not a directory: {0}")]
    NotADirectory(String),
    #[error("is a directory: {0}")]
    IsADirectory(String),
    #[error("not a symlink: {0}")]
    NotASymlink(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error("corrupt filesystem structure: {0}")]
    Corrupt(String),
    #[error("unsupported feature: {0}")]
    Unsupported(String),
    #[error("too many levels of symbolic links: {0}")]
    SymlinkLoop(String),
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("device error: {0}")]
    Device(#[from] BlockError),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("read-only: {0}")]
    ReadOnly(String),
    #[error("operation cancelled")]
    Cancelled,
}

impl FsError {
    pub fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        FsError::Io {
            context: context.into(),
            source,
        }
    }
    pub fn corrupt(msg: impl Into<String>) -> Self {
        FsError::Corrupt(msg.into())
    }
    /// Stable machine-readable error code (used in JSON output and reports).
    pub fn code(&self) -> &'static str {
        match self {
            FsError::NotFound(_) => "not_found",
            FsError::NotADirectory(_) => "not_a_directory",
            FsError::IsADirectory(_) => "is_a_directory",
            FsError::NotASymlink(_) => "not_a_symlink",
            FsError::AlreadyExists(_) => "already_exists",
            FsError::Corrupt(_) => "corrupt",
            FsError::Unsupported(_) => "unsupported",
            FsError::SymlinkLoop(_) => "symlink_loop",
            FsError::InvalidPath(_) => "invalid_path",
            FsError::Device(_) => "device_error",
            FsError::Io { source, .. } if source.raw_os_error() == Some(28) => "no_space",
            FsError::Io { source, .. } if source.kind() == std::io::ErrorKind::StorageFull => {
                "no_space"
            }
            FsError::Io { .. } => "io_error",
            FsError::ReadOnly(_) => "read_only",
            FsError::Cancelled => "cancelled",
        }
    }
}

pub type Result<T> = std::result::Result<T, FsError>;
