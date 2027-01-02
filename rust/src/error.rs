//! Errors as PostgreSQL reports them: a five-character SQLSTATE and a message.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Mutex, PoisonError};

/// Result of everything that can end a statement.
pub type Res<T> = Result<T, PgError>;

/// An error with its SQLSTATE.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgError {
    /// Five characters, such as `22P02`.
    pub code: &'static str,
    pub message: Cow<'static, str>,
    pub more: Option<Box<More>>,
}

/// What drivers can read beside the message. Empty: not known.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct More {
    pub detail: String,
    pub hint: String,
    pub schema: String,
    pub table: String,
    pub column: String,
    pub constraint: String,
    /// In which function it happened.
    pub context: String,
    /// Where in the statement, in characters from 1 on. 0: nobody knows.
    pub position: usize,
}

/// A code that somebody has made up, as one that lasts.
pub fn known_code(code: &str) -> &'static str {
    static KNOWN: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
    let mut all = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(c) = all.get(code) {
        return c;
    }
    // Nobody needs so many different ones.
    if all.len() > 10_000 {
        return "P0001";
    }
    let c: &'static str = Box::leak(code.to_owned().into_boxed_str());
    all.insert(c);
    c
}

impl PgError {
    fn with(mut self, f: impl FnOnce(&mut More)) -> PgError {
        f(self.more.get_or_insert_with(Box::default));
        self
    }

    pub fn detail(self, text: impl Into<String>) -> PgError {
        self.with(|m| m.detail = text.into())
    }

    pub fn at(self, position: usize) -> PgError {
        self.with(|m| m.position = position)
    }

    pub fn hint(self, text: impl Into<String>) -> PgError {
        self.with(|m| m.hint = text.into())
    }

    /// The table that the error is about, by its name inside.
    pub fn table(self, name: &str) -> PgError {
        let (schema, table) = crate::schema::split_name(name);
        self.with(|m| (m.schema, m.table) = (schema.to_owned(), table.to_owned()))
    }

    /// Another level of calls around the place of the error.
    pub fn context(self, text: &str) -> PgError {
        self.with(|m| {
            if !m.context.is_empty() {
                m.context.push('\n');
            }
            m.context.push_str(text);
            // It was the place in another text.
            m.position = 0;
        })
    }

    pub fn named_table(self, name: &str) -> PgError {
        self.with(|m| name.clone_into(&mut m.table))
    }

    pub fn named_schema(self, name: &str) -> PgError {
        self.with(|m| name.clone_into(&mut m.schema))
    }

    pub fn column(self, name: &str) -> PgError {
        self.with(|m| name.clone_into(&mut m.column))
    }

    pub fn constraint(self, name: &str) -> PgError {
        self.with(|m| crate::schema::short_name(name).clone_into(&mut m.constraint))
    }
}

impl fmt::Display for PgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PgError {}

impl From<std::io::Error> for PgError {
    fn from(e: std::io::Error) -> Self {
        pg_err("58030", format!("input/output error: {e}"))
    }
}

/// An error with SQLSTATE `code`.
pub fn pg_err(code: &'static str, message: impl Into<Cow<'static, str>>) -> PgError {
    PgError { code, message: message.into(), more: None }
}

/// Return an error from a function with result [`Res`]: `fail!("22P02", "invalid input: {x}")`.
#[macro_export]
macro_rules! fail {
    ($code:expr, $($arg:tt)+) => {
        return Err($crate::error::pg_err($code, format!($($arg)+)))
    };
}
