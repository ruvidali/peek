//! The registry of spreadsheets, in `config.toml` under peek's home dir. Nothing caches it: the
//! engine re-reads it on every call, so `agent = "none"` reaches a running `peek mcp` on its next
//! tool call.

use crate::engine::model::{Alias, ColumnName, SpreadsheetId};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Home {
    dir: PathBuf,
    state: PathBuf,
}

impl Home {
    /// `$PEEK_HOME` for everything, else `<config dir>/peek` (`~/Library/Application
    /// Support/peek` on macOS) with the audit log under `<state dir>/peek` where the platform
    /// has one (`~/.local/state/peek` on Linux).
    pub fn resolve() -> Result<Self, ConfigError> {
        if let Some(dir) = std::env::var_os("PEEK_HOME") {
            return Ok(Home::at(Path::new(&dir)));
        }
        let dir = dirs::config_dir()
            .map(|d| d.join("peek"))
            .ok_or(ConfigError::NoHome)?;
        let state = dirs::state_dir().map_or_else(|| dir.clone(), |d| d.join("peek"));
        Ok(Home { dir, state })
    }

    pub fn at(dir: &Path) -> Self {
        Home {
            dir: dir.to_owned(),
            state: dir.to_owned(),
        }
    }

    pub fn audit_path(&self) -> PathBuf {
        self.state.join("audit.jsonl")
    }

    /// Where agents' proposals wait for a human. `engine::ledger` owns what is inside.
    pub fn proposals_dir(&self) -> PathBuf {
        self.state.join("proposals")
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join("config.toml")
    }
}

/// What agents may do with one spreadsheet, each level including the one before. Agents never
/// write, whatever the grant: at `propose` they may ask, and a human approves or rejects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Grant {
    /// Invisible to agents: not listed, and every call fails as if unregistered.
    None,
    Read,
    Propose,
}

impl Grant {
    pub fn as_str(self) -> &'static str {
        match self {
            Grant::None => "none",
            Grant::Read => "read",
            Grant::Propose => "propose",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SheetEntry {
    pub alias: Alias,
    pub id: SpreadsheetId,
    pub agent: Grant,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_columns: Vec<ColumnName>,
    /// Overrides the built-in contact patterns and the email sniff, never `blocked_columns`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unblocked_columns: Vec<ColumnName>,
}

impl SheetEntry {
    pub fn new(alias: Alias, id: SpreadsheetId, agent: Grant) -> Self {
        SheetEntry {
            alias,
            id,
            agent,
            blocked_columns: Vec::new(),
            unblocked_columns: Vec::new(),
        }
    }

    /// Blocks `column` for agents whatever its header or contents, and drops any unblock.
    pub fn block(&mut self, column: &ColumnName) {
        self.unblocked_columns
            .retain(|c| !c.matches(column.as_str()));
        if !self
            .blocked_columns
            .iter()
            .any(|c| c.matches(column.as_str()))
        {
            self.blocked_columns.push(column.clone());
        }
    }

    /// Opens `column` to agents even if its header or contents look like contact data.
    pub fn unblock(&mut self, column: &ColumnName) {
        self.blocked_columns.retain(|c| !c.matches(column.as_str()));
        if !self
            .unblocked_columns
            .iter()
            .any(|c| c.matches(column.as_str()))
        {
            self.unblocked_columns.push(column.clone());
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, rename = "sheet")]
    sheets: Vec<SheetEntry>,
}

impl Config {
    /// A missing file is an empty registry. A file or directory other users can write is
    /// refused, because whoever writes it decides what agents may read.
    pub fn load(home: &Home) -> Result<Self, ConfigError> {
        let path = home.config_path();
        match fs::metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(source) => return Err(ConfigError::Io { path, source }),
            Ok(meta) => refuse_if_writable_by_others(&path, &meta)?,
        }
        let dir = &home.dir;
        let dir_meta = fs::metadata(dir).map_err(|source| ConfigError::Io {
            path: dir.clone(),
            source,
        })?;
        refuse_if_writable_by_others(dir, &dir_meta)?;
        let text = fs::read_to_string(&path).map_err(|source| ConfigError::Io {
            path: path.clone(),
            source,
        })?;
        let config: Config = toml::from_str(&text).map_err(|e| ConfigError::Parse {
            path: path.clone(),
            message: e.message().to_owned(),
        })?;
        config.refuse_duplicates()?;
        Ok(config)
    }

    pub fn sheets(&self) -> &[SheetEntry] {
        &self.sheets
    }

    pub fn by_alias(&self, alias: &Alias) -> Option<&SheetEntry> {
        self.sheets.iter().find(|s| &s.alias == alias)
    }

    pub fn by_id(&self, id: &SpreadsheetId) -> Option<&SheetEntry> {
        self.sheets.iter().find(|s| &s.id == id)
    }

    pub fn by_alias_mut(&mut self, alias: &Alias) -> Option<&mut SheetEntry> {
        self.sheets.iter_mut().find(|s| &s.alias == alias)
    }

    pub fn add(&mut self, entry: SheetEntry) -> Result<(), ConfigError> {
        self.sheets.push(entry);
        let checked = self.refuse_duplicates();
        if checked.is_err() {
            self.sheets.pop();
        }
        checked
    }

    /// Replaces `config.toml` whole: written at 0600 under a temporary name in a 0700
    /// directory, then renamed, so a reader never sees half a file. Comments are not kept.
    pub fn save(&self, home: &Home) -> Result<(), ConfigError> {
        let path = home.config_path();
        let io_at = |path: &Path| {
            let path = path.to_owned();
            move |source| ConfigError::Io { path, source }
        };
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&home.dir)
            .map_err(io_at(&home.dir))?;
        let text = toml::to_string(self).expect("the registry serializes");
        let tmp = home
            .dir
            .join(format!(".config.toml.{}.tmp", std::process::id()));
        let written = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| {
                f.write_all(text.as_bytes())?;
                f.sync_all()
            })
            .and_then(|()| fs::rename(&tmp, &path));
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(io_at(&path)(e));
        }
        Ok(())
    }

    fn refuse_duplicates(&self) -> Result<(), ConfigError> {
        let (mut aliases, mut ids) = (HashSet::new(), HashSet::new());
        for s in &self.sheets {
            if !aliases.insert(&s.alias) {
                return Err(ConfigError::Duplicate {
                    what: "alias",
                    value: s.alias.to_string(),
                });
            }
            if !ids.insert(&s.id) {
                return Err(ConfigError::Duplicate {
                    what: "id",
                    value: s.id.to_string(),
                });
            }
        }
        Ok(())
    }
}

fn refuse_if_writable_by_others(path: &Path, meta: &fs::Metadata) -> Result<(), ConfigError> {
    if meta.permissions().mode() & 0o022 != 0 {
        return Err(ConfigError::InsecurePermissions {
            path: path.to_owned(),
        });
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("no config directory found; set PEEK_HOME")]
    NoHome,
    #[error("{} is writable by other users; run `chmod go-w {}`", path.display(), path.display())]
    InsecurePermissions { path: PathBuf },
    #[error("{}: {message}", path.display())]
    Parse { path: PathBuf, message: String },
    #[error("config.toml registers {what} {value:?} twice")]
    Duplicate { what: &'static str, value: String },
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const ID: &str = "1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcd";

    /// Writes `config.toml` the way `peek sheet add` will: mode 0600 in a 0700 dir.
    pub fn write_config(dir: &Path, toml: &str) -> Home {
        let path = dir.join("config.toml");
        fs::write(&path, toml).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        Home::at(dir)
    }

    fn load(toml: &str) -> Result<Config, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        Config::load(&write_config(dir.path(), toml))
    }

    #[test]
    fn missing_file_is_an_empty_registry() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            Config::load(&Home::at(dir.path()))
                .unwrap()
                .sheets()
                .is_empty()
        );
    }

    #[test]
    fn registry_entries_parse_with_their_column_rules() {
        let config = load(&format!(
            r#"
            [[sheet]]
            alias = "accounts"
            id = "{ID}"
            agent = "read"
            blocked_columns = ["Name"]
            unblocked_columns = ["Contact Status"]

            [[sheet]]
            alias = "private"
            id = "https://docs.google.com/spreadsheets/d/{ID}x/edit"
            agent = "none"

            [[sheet]]
            alias = "intake"
            id = "{ID}y"
            agent = "propose"
            "#
        ))
        .unwrap();
        let intake = config.by_alias(&Alias::parse("intake").unwrap()).unwrap();
        assert_eq!(intake.agent, Grant::Propose);
        let accounts = config.by_alias(&Alias::parse("accounts").unwrap()).unwrap();
        assert_eq!(accounts.agent, Grant::Read);
        assert_eq!(accounts.blocked_columns, [ColumnName::new("Name")]);
        assert_eq!(
            accounts.unblocked_columns,
            [ColumnName::new("Contact Status")]
        );
        let private = config
            .by_id(&SpreadsheetId::parse(&format!("{ID}x")).unwrap())
            .unwrap();
        assert_eq!(private.alias, Alias::parse("private").unwrap());
        assert_eq!(private.agent, Grant::None);
        assert!(private.blocked_columns.is_empty());
    }

    #[test]
    fn typos_and_missing_grants_fail_loudly() {
        let entry = |extra: &str| format!("[[sheet]]\nalias = \"a\"\nid = \"{ID}\"\n{extra}");
        let misspelled = load(&entry("agent = \"read\"\nblocked_colums = [\"Name\"]"));
        assert!(matches!(misspelled, Err(ConfigError::Parse { .. })));
        assert!(matches!(load(&entry("")), Err(ConfigError::Parse { .. })));
        assert!(matches!(
            load(&entry("agent = \"write\"")),
            Err(ConfigError::Parse { .. })
        ));
        assert!(matches!(
            load("[[sheet]]\nalias = \"Bad Alias\""),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn duplicate_aliases_and_ids_are_refused() {
        let two = |a: &str, b: &str, id_b: &str| {
            format!(
                "[[sheet]]\nalias = \"{a}\"\nid = \"{ID}\"\nagent = \"read\"\n\
                 [[sheet]]\nalias = \"{b}\"\nid = \"{id_b}\"\nagent = \"read\"\n"
            )
        };
        assert!(matches!(
            load(&two("a", "a", &format!("{ID}x"))),
            Err(ConfigError::Duplicate { what: "alias", .. })
        ));
        assert!(matches!(
            load(&two("a", "b", ID)),
            Err(ConfigError::Duplicate { what: "id", .. })
        ));
    }

    #[test]
    fn saved_entries_load_back_with_their_column_rules() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(&dir.path().join("peek"));
        let mut config = Config::default();
        let alias = Alias::parse("accounts").unwrap();
        let id = SpreadsheetId::parse(ID).unwrap();
        config
            .add(SheetEntry::new(alias.clone(), id.clone(), Grant::Read))
            .unwrap();
        let duplicate = SheetEntry::new(Alias::parse("other").unwrap(), id, Grant::None);
        assert!(matches!(
            config.add(duplicate),
            Err(ConfigError::Duplicate { what: "id", .. })
        ));
        let entry = config.by_alias_mut(&alias).unwrap();
        entry.block(&ColumnName::new("Name"));
        entry.unblock(&ColumnName::new("Contact Status"));
        entry.block(&ColumnName::new("contact status"));
        entry.unblock(&ColumnName::new("name"));
        config.save(&home).unwrap();

        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&home.config_path()), 0o600);
        assert_eq!(mode(home.dir()), 0o700);
        let loaded = Config::load(&home).unwrap();
        assert_eq!(loaded.sheets().len(), 1);
        let entry = loaded.by_alias(&alias).unwrap();
        assert_eq!(entry.agent, Grant::Read);
        assert_eq!(entry.blocked_columns, [ColumnName::new("contact status")]);
        assert_eq!(entry.unblocked_columns, [ColumnName::new("name")]);
    }

    #[test]
    fn config_writable_by_others_is_refused() {
        for (file_mode, dir_mode) in [
            (0o620, 0o700),
            (0o602, 0o700),
            (0o600, 0o770),
            (0o600, 0o707),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let home = write_config(dir.path(), "");
            fs::set_permissions(home.config_path(), fs::Permissions::from_mode(file_mode)).unwrap();
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(dir_mode)).unwrap();
            let result = Config::load(&home);
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                matches!(result, Err(ConfigError::InsecurePermissions { .. })),
                "file {file_mode:o} dir {dir_mode:o}"
            );
        }
    }
}
