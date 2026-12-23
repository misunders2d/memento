//! Small disposable facts kept across restarts: one JSON file each in the data directory,
//! not a table. Backups and exports leave it out, and a missing, damaged or foreign file
//! only means the work behind it is done again.
use memento_core::{Result, Store};
use serde_json::{Value, json};

/// What was last written for this database.
pub fn read(store: &Store, file: &str) -> Option<Value> {
    let saved = std::fs::read(store.data_dir().join(file)).ok()?;
    let saved: Value = serde_json::from_slice(&saved).ok()?;
    (saved["db_uuid"].as_str()? == uuid(store).ok()?).then_some(saved)
}
/// Replaces the file; `value` is an object and gets the database's identity.
pub fn write(store: &Store, file: &str, mut value: Value) -> Result<()> {
    value["db_uuid"] = json!(uuid(store)?);
    let path = store.data_dir().join(file);
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, value.to_string())?;
    std::fs::rename(temporary, path)?;
    Ok(())
}
fn uuid(store: &Store) -> Result<String> {
    store.read(|tx| {
        Ok(tx.sql().query_row(
            "SELECT db_uuid FROM runtime_state WHERE singleton=1",
            [],
            |r| r.get(0),
        )?)
    })
}
