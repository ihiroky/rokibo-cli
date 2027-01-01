use std::fmt;

use crate::proto::trackball::ErrorCode as Code;

/// The discriminant is the exit code, except for `Timeout` and `Refused`. clap uses 2 for invalid arguments.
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
    /// ZMK Studio refused the request without a reason.
    Refused,
}

impl Kind {
    pub fn exit_code(self) -> u8 {
        match self {
            // `set` has already turned a timeout that matters into another kind.
            Kind::Timeout | Kind::Refused => Kind::Failed as u8,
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

/// The subsystems number their errors the same way.
pub fn device_error(code: i32, message: &str) -> Error {
    match Code::try_from(code).unwrap_or_default() {
        Code::Locked => Error::locked(),
        Code::InvalidArgument => {
            Error::usage("機器が値を受け付けませんでした。設定は変わっていません。")
        }
        Code::Conflict => Error::new(
            Kind::Conflict,
            "読み取り後に設定が変わったため、中止しました。もう一度実行してください。",
        ),
        Code::UnsavedChanges => Error::new(
            Kind::Conflict,
            "保存していない変更が機器に残っています。変更したアプリで保存するか、--discard-unsaved を付けて破棄してください。",
        ),
        Code::Unsupported => {
            Error::failed("このファームウェアは、指定した設定の変更に対応していません。")
        }
        Code::StorageFailed => Error::failed("機器が保存に失敗しました。設定は元の値のままです。"),
        Code::StateUnknown => Error::new(
            Kind::Unknown,
            "保存に失敗し、一部の設定だけが変わった可能性があります。現在の値を確認し、必要ならキーボードを再起動してください。",
        ),
        Code::PeripheralUnavailable => {
            Error::failed("右側が接続されていません。設定は変わっていません。")
        }
        _ => Error::failed(format!("機器が操作を拒否しました: {}", message)),
    }
}
