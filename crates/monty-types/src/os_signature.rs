//! What each OS call looks like to a host: its name and who answers it.
//!
//! The bindings' handler types are handwritten (`osCalls.ts`, Python's `OsFunction`).
//! Each binding exposes the names to a test, which fails when its types miss a call.

use strum::IntoEnumIterator;

use crate::os::OsFunctionKind;

/// Who answers an OS call on the host side, when a feed runs to completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsDelivery {
    /// A mount or the host's `os` handler.
    OsHandler,
    /// The binding, by waiting. It never reaches an `os` handler; only hosts
    /// driving suspensions themselves see the call.
    SystemSleep,
    /// The binding itself, from the modules and functions the host registered;
    /// never reaches an `os` handler.
    Binding,
}

impl OsFunctionKind {
    /// Every kind, in declaration order.
    pub fn all() -> impl Iterator<Item = Self> {
        Self::iter()
    }

    /// The name hosts receive, e.g. `Path.stat`. Two kinds share `import_stubs`.
    #[must_use]
    pub fn name(self) -> &'static str {
        self.into()
    }

    /// Whether the host's `os` handler or the binding answers this call.
    /// Lists every kind, so a new call must state its delivery.
    #[must_use]
    pub fn delivery(self) -> OsDelivery {
        match self {
            Self::Import | Self::ImportStubs | Self::ImportTypeFile | Self::GetTypeHints => OsDelivery::Binding,
            Self::SystemSleep | Self::AsyncSystemSleep => OsDelivery::SystemSleep,
            Self::Exists
            | Self::IsFile
            | Self::IsDir
            | Self::IsSymlink
            | Self::ReadText
            | Self::ReadBytes
            | Self::Stat
            | Self::Iterdir
            | Self::Scan
            | Self::Resolve
            | Self::Absolute
            | Self::WriteText
            | Self::AppendText
            | Self::WriteBytes
            | Self::AppendBytes
            | Self::WriteBytesAt
            | Self::Open
            | Self::CreateExclusive
            | Self::Mkdir
            | Self::Unlink
            | Self::Rmdir
            | Self::Rename
            | Self::Getenv
            | Self::GetEnviron
            | Self::DateToday
            | Self::DateTimeNow
            | Self::Urandom
            | Self::Time
            | Self::Sleep
            | Self::AsyncSleep => OsDelivery::OsHandler,
        }
    }
}
