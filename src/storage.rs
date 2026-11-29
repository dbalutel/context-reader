//! The JSON files in the data folder. They're read from disk each time, so `add-user` and `set-password` take
//! effect without a restart.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

use serde_json::{Map, Value};

pub type Records = Map<String, Value>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JsonFile {
    Users,
    Sessions,
    Library,
}

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("{0}: {1}")]
    Io(PathBuf, std::io::Error),
    /// Says where the problem is, but never quotes the file: it may hold password hashes.
    #[error("{0} is corrupt ({1})")]
    Corrupt(PathBuf, String),
}

pub struct Store {
    data: PathBuf,
    /// Held for each read-change-write. Never wait for the network or a request body inside an update.
    lock: Mutex<()>,
}

/// The files one update has read. Those changed through `edit` are saved when the update succeeds.
pub struct Transaction<'a> {
    store: &'a Store,
    files: Vec<Loaded>,
}

struct Loaded {
    file: JsonFile,
    records: Records,
    changed: bool,
}

impl JsonFile {
    fn name(self) -> &'static str {
        match self {
            JsonFile::Users => "users",
            JsonFile::Sessions => "sessions",
            JsonFile::Library => "library",
        }
    }
}

impl Store {
    pub fn new(data: &Path) -> Self {
        Store { data: data.into(), lock: Mutex::new(()) }
    }

    /// The file's records; none if it doesn't exist yet. A corrupt file is an error, so it's never overwritten.
    pub fn read(&self, file: JsonFile) -> Result<Records, StorageError> {
        let path = self.data.join(file.name()).with_extension("json");
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| StorageError::Corrupt(path, format!("line {}, column {}", e.line(), e.column()))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Records::new()),
            Err(e) => Err(StorageError::Io(path, e)),
        }
    }

    /// Read and change files with no other update in between. If `change` fails, nothing is saved.
    pub fn update<T, E: From<StorageError>>(
        &self,
        change: impl FnOnce(&mut Transaction) -> Result<T, E>,
    ) -> Result<T, E> {
        // after a panic nothing was half-saved, so the lock is still good
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut tx = Transaction { store: self, files: Vec::new() };
        let result = change(&mut tx)?;
        for loaded in tx.files.iter().filter(|f| f.changed) {
            self.write(loaded.file, &loaded.records)?;
        }
        Ok(result)
    }

    fn write(&self, file: JsonFile, records: &Records) -> Result<(), StorageError> {
        let path = self.data.join(file.name()).with_extension("json");
        let tmp = path.with_extension("tmp");
        serde_json::to_vec(records)
            .map_err(Into::into)
            .and_then(|json| std::fs::write(&tmp, json))
            .and_then(|()| std::fs::rename(&tmp, &path)) // atomic: a crash never leaves a half-written file
            .map_err(|e| StorageError::Io(path, e))
    }
}

impl Transaction<'_> {
    pub fn read(&mut self, file: JsonFile) -> Result<&Records, StorageError> {
        self.load(file).map(|loaded| &loaded.records)
    }

    pub fn edit(&mut self, file: JsonFile) -> Result<&mut Records, StorageError> {
        let loaded = self.load(file)?;
        loaded.changed = true;
        Ok(&mut loaded.records)
    }

    fn load(&mut self, file: JsonFile) -> Result<&mut Loaded, StorageError> {
        let index = match self.files.iter().position(|loaded| loaded.file == file) {
            Some(index) => index,
            None => {
                self.files.push(Loaded { file, records: self.store.read(file)?, changed: false });
                self.files.len() - 1
            }
        };
        Ok(&mut self.files[index])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        (dir, store)
    }

    fn put(store: &Store, key: &str) -> Result<(), StorageError> {
        store.update(|tx| {
            tx.edit(JsonFile::Users)?.insert(key.into(), json!({"name": key}));
            Ok(())
        })
    }

    #[test]
    fn missing_json_is_empty() {
        let (dir, store) = store();
        assert!(store.read(JsonFile::Library).unwrap().is_empty());
        put(&store, "ann").unwrap();
        assert_eq!(store.read(JsonFile::Users).unwrap()["ann"]["name"], "ann");
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|f| f.unwrap().file_name()).collect();
        assert_eq!(names, ["users.json"], "only changed files are written, and no temporary file is left");
    }

    #[test]
    fn corrupt_json_is_not_overwritten() {
        for bad in ["", "{\"ann\": {", "[]", "null", "{} trailing", "\u{feff}{}"] {
            let (dir, store) = store();
            let path = dir.path().join("users.json");
            std::fs::write(&path, bad).unwrap();
            assert!(matches!(store.read(JsonFile::Users), Err(StorageError::Corrupt(p, _)) if p == path), "{bad:?}");
            match put(&store, "bob") {
                Err(StorageError::Corrupt(p, _)) => assert_eq!(p, path, "{bad:?}"),
                other => panic!("{bad:?}: {other:?}"),
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
    }

    #[test]
    fn failed_update_writes_nothing() {
        let (dir, store) = store();
        put(&store, "ann").unwrap();
        std::fs::write(dir.path().join("library.json"), "oops").unwrap();
        let before = std::fs::read(dir.path().join("users.json")).unwrap();
        let failed: Result<(), StorageError> = store.update(|tx| {
            tx.edit(JsonFile::Users)?.clear();
            tx.edit(JsonFile::Sessions)?.insert("x".into(), json!(1));
            tx.edit(JsonFile::Library)?; // corrupt, so nothing is saved
            Ok(())
        });
        assert!(matches!(failed, Err(StorageError::Corrupt(p, _)) if p.ends_with("library.json")));
        assert_eq!(std::fs::read(dir.path().join("users.json")).unwrap(), before);
        assert!(!dir.path().join("sessions.json").exists());
        put(&store, "bob").expect("the lock is free again");
    }

    #[test]
    fn unknown_fields_survive() {
        let (dir, store) = store();
        // the numbers are ones that a rounding parser changes
        let text = r#"{"b": {"z": 1, "a": [1.0, null, "ж"], "t": 1700000000000.1235, "n": 0.1, "big": 9007199254740993}, "a": {}}"#;
        std::fs::write(dir.path().join("users.json"), text).unwrap();
        put(&store, "new").unwrap();
        let saved = std::fs::read_to_string(dir.path().join("users.json")).unwrap();
        let compact = text.replace(": ", ":").replace(", ", ",");
        assert_eq!(saved, compact.replace("\"a\":{}}", "\"a\":{},\"new\":{\"name\":\"new\"}}"));
    }

    /// Needs serde_json's `float_roundtrip` feature: without it, some numbers change a little on each save.
    #[test]
    fn saved_numbers_stay_exact() {
        let (_dir, store) = store();
        let times: Vec<f64> = (0..20_000).map(|i| 1_700_000_000_000.0 + f64::from(i) * 7_654_321.123_456_7).collect();
        let fractions: Vec<f64> = (1..20_000).map(|i| 1.0 / f64::from(i)).collect();
        let saved: Result<(), StorageError> = store.update(|tx| {
            tx.edit(JsonFile::Library)?.insert("numbers".into(), json!([times, fractions]));
            Ok(())
        });
        saved.unwrap();
        let read = &store.read(JsonFile::Library).unwrap()["numbers"];
        for (list, expected) in [(&read[0], &times), (&read[1], &fractions)] {
            let changed = list.as_array().unwrap().iter().zip(expected).filter(|(a, b)| a.as_f64() != Some(**b));
            assert_eq!(changed.count(), 0, "numbers changed");
        }
    }

    #[test]
    fn simultaneous_updates_are_all_saved() {
        let (_dir, store) = store();
        std::thread::scope(|scope| {
            for i in 0..16 {
                let store = &store;
                scope.spawn(move || put(store, &i.to_string()).unwrap());
            }
        });
        assert_eq!(store.read(JsonFile::Users).unwrap().len(), 16);
    }
}
