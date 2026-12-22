use std::collections::BTreeMap;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};

use crate::Error;

/// The most entries, and the most bytes of a name and of a value.
const ENTRIES: usize = 16;
const NAME: usize = 100;
const VALUE: usize = 500;

/// What a program says of a version or a workspace, by names it picks,
/// such as `subs.step`. Whoever can read the one can read it. It is never
/// checked, so it lets nobody do anything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metadata(pub BTreeMap<String, String>);

impl Metadata {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// Refused if it is too big to keep.
    pub fn check(&self) -> Result<(), Error> {
        let fits = |(name, value): (&String, &String)| name.len() <= NAME && value.len() <= VALUE;
        match self.0.len() <= ENTRIES && self.0.iter().all(fits) {
            true => Ok(()),
            false => Err(Error::Refused(
                "metadata is at most 16 entries, with names of 100 bytes and values of 500",
            )),
        }
    }
}

impl<const N: usize> From<[(&str, &str); N]> for Metadata {
    fn from(entries: [(&str, &str); N]) -> Self {
        let entries = entries.into_iter();
        Self(
            entries
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
        )
    }
}

impl ToSql for Metadata {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        let json = serde_json::to_string(&self.0);
        let json = json.map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
        Ok(json.into())
    }
}

impl FromSql for Metadata {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let json = serde_json::from_str(value.as_str()?);
        json.map(Self)
            .map_err(|error| FromSqlError::Other(error.into()))
    }
}
