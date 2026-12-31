//! A database of the first public version is brought up to date by the start.

use rusqlite::Connection;
use servegitd::db::Db;
use std::path::Path;

fn columns(db: &Path) -> Vec<String> {
    let sql = "SELECT m.name || '.' || c.name FROM sqlite_master m, pragma_table_info(m.name) c WHERE m.type = 'table' ORDER BY 1";
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    stmt.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
}

#[test]
fn an_old_database_gets_every_column_of_a_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = (dir.path().join("old.db"), dir.path().join("new.db"));
    Connection::open(&old).unwrap().execute_batch(include_str!("data/schema-0.1.0.sql")).unwrap();
    for db in [&old, &new] {
        Db::open(db, "default").unwrap();
    }
    let has = columns(&old);
    let missing: Vec<String> = columns(&new).into_iter().filter(|c| !has.contains(c)).collect();
    assert!(missing.is_empty(), "{missing:?}");
}
