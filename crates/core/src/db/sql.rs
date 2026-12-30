//! Trusted SQL strings that raw query entry points accept.

use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

/// A SQL string vouched for as safe to execute without parameter interpolation: either a `'static`
/// string literal or a runtime string wrapped in [`AssertSqlSafe`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SqlStr(Inner);

#[derive(Clone, PartialEq, Eq, Hash)]
enum Inner {
    Static(&'static str),
    Owned(Arc<str>),
}

impl SqlStr {
    /// Wraps a static SQL literal without allocating.
    #[must_use]
    pub const fn from_static(sql: &'static str) -> Self {
        Self(Inner::Static(sql))
    }

    /// Returns the SQL string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            Inner::Static(sql) => sql,
            Inner::Owned(sql) => sql,
        }
    }
}

impl Deref for SqlStr {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl AsRef<str> for SqlStr {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for SqlStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for SqlStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

/// Marks a runtime-built SQL string as safe to execute.
///
/// Never wrap untrusted user input in `AssertSqlSafe`; bind values as parameters instead.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AssertSqlSafe<S>(pub S);

/// A string that can be converted into a trusted [`SqlStr`].
///
/// Implemented for `'static` string literals, [`SqlStr`], and [`AssertSqlSafe`].
pub trait SqlSafeStr {
    /// Converts this value into a [`SqlStr`].
    fn into_sql_str(self) -> SqlStr;
}

impl SqlSafeStr for &'static str {
    fn into_sql_str(self) -> SqlStr {
        SqlStr::from_static(self)
    }
}

impl SqlSafeStr for SqlStr {
    fn into_sql_str(self) -> SqlStr {
        self
    }
}

impl<S: Into<String>> SqlSafeStr for AssertSqlSafe<S> {
    fn into_sql_str(self) -> SqlStr {
        SqlStr(Inner::Owned(Arc::from(self.0.into())))
    }
}
