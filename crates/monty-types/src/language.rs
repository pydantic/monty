use strum::{Display, EnumString, IntoStaticStr};

/// A language a Monty sandbox runs, which selects the worker runtime that hosts it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Display, EnumString, IntoStaticStr, serde::Serialize, serde::Deserialize,
)]
#[strum(serialize_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum Language {
    /// Python, the `monty` runtime.
    #[strum(serialize = "python", serialize = "py")]
    Python,
    /// JavaScript, the `monty-js` runtime.
    #[strum(serialize = "javascript", serialize = "js")]
    JavaScript,
    /// TypeScript, also the `monty-js` runtime: types are stripped, not checked.
    #[strum(serialize = "typescript", serialize = "ts")]
    TypeScript,
}

impl Language {
    /// The language's canonical lower-case name, the first spelling `FromStr` accepts.
    #[must_use]
    pub fn name(self) -> &'static str {
        self.into()
    }

    /// The language a source file's extension implies, if any.
    #[must_use]
    pub fn from_extension(extension: &str) -> Option<Self> {
        match extension {
            "py" => Some(Self::Python),
            "js" | "mjs" | "cjs" | "jsx" => Some(Self::JavaScript),
            "ts" | "mts" | "cts" | "tsx" => Some(Self::TypeScript),
            _ => None,
        }
    }
}
