//! Service-account identity and OAuth scopes. Key custody and token minting land with the
//! Google backend.

use std::fmt;

/// Sheets scopes only. peek never asks for Drive, since it neither lists nor searches files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    ReadOnly,
    ReadWrite,
}

/// The address users share spreadsheets with. Safe to print.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceAccountEmail(String);

impl ServiceAccountEmail {
    pub fn parse(s: &str) -> Option<Self> {
        let (name, domain) = s.split_once('@')?;
        let ok = !name.is_empty() && domain.ends_with(".gserviceaccount.com");
        ok.then(|| ServiceAccountEmail(s.to_owned()))
    }
}

impl fmt::Display for ServiceAccountEmail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
