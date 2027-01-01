use std::fmt;

/// The discriminant is the exit code, except for `Timeout`. clap uses 2 for invalid arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Failed = 1,
    Usage = 2,
    Locked = 3,
    /// Another client changed the settings, or left changes unsaved.
    Conflict = 4,
    /// The settings may or may not have changed.
    Unknown = 5,
    /// No response to a request.
    Timeout,
}

impl Kind {
    pub fn exit_code(self) -> u8 {
        match self {
            // `set` has already turned a timeout that matters into another kind.
            Kind::Timeout => Kind::Failed as u8,
            kind => kind as u8,
        }
    }
}

#[derive(Debug)]
pub struct Error {
    pub kind: Kind,
    message: String,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(Kind::Failed, message)
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(Kind::Usage, message)
    }

    pub fn locked() -> Self {
        Self::new(
            Kind::Locked,
            "キーボードの Studio がロックされています。Tab、Backspace の順に押したまま C または , を押して解除してください。--wait-unlock を付けると解除を待ちます。",
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
