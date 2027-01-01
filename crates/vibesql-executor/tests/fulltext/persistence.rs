//! Exercise the storage API, real dump loaders and the WAL emitted by SQL DML and ALTER.

use std::path::Path;

use vibesql_ast::{Statement, TruncateTableStmt};
use vibesql_executor::{
    load_sql_dump, rebuild_pending_expression_indexes, CreateIndexExecutor, CreateTableExecutor,
    TruncateTableExecutor,
};
use vibesql_parser::Parser;
use vibesql_storage::{
    database::indexes::{
        fulltext::{Bm25Params, FulltextQuery},
        IndexData,
    },
    wal::{CheckpointWriter, PersistenceConfig, PersistenceEngine, RecoveryManager, WalHeader},
    Database, FulltextIndexMetadata, StorageError,
};

use super::{ok, FulltextIndex, SqlValue};

fn assert_index(db: &Database, schema: &str, name: &str, table: &str, fields: &[&str]) {
    let qualified = format!("{schema}.{name}");
    let lookup = db.lookup_fulltext_index(&qualified).unwrap();
    assert_eq!(
        lookup.metadata(),
        &FulltextIndexMetadata {
            index_name: name.into(),
            table_name: table.into(),
            schema: schema.into(),
            columns: fields.iter().map(|c| c.to_string()).collect(),
        }
    );
    assert!(!db.index_exists(&qualified));
    assert!(!db.catalog.index_name_exists_in_schema(schema, name));

    let table = db.get_table(&format!("{schema}.{table}")).unwrap();
    let fresh = FulltextIndex::from_documents(table.scan_live().map(|(pos, row)| {
        let values = fields.iter().filter_map(|c| {
            match &row.values[table.schema.get_column_index(c).unwrap()] {
                SqlValue::Varchar(text) => Some(text.as_str()),
                _ => None,
            }
        });
        (pos as u64, values)
    }));
    assert_eq!(**lookup.index(), fresh);
    let query = FulltextQuery::parse("green pear");
    assert_eq!(
        lookup.index().search(&query, &Bm25Params::default()),
        fresh.search(&query, &Bm25Params::default())
    );
}

fn snapshots(db: &Database, dir: &Path) -> Vec<Database> {
    let binary = dir.join("db.vbsql");
    db.save_binary(&binary).unwrap();
    let json = dir.join("db.json");
    db.save_json(&json).unwrap();
    let dump = dir.join("db.sql");
    db.save_sql_dump(&dump).unwrap();
    vec![
        Database::load_binary(binary).unwrap(),
        Database::load_json(json).unwrap(),
        load_sql_dump(dump).unwrap(),
    ]
}

fn session_tables(db: &mut Database) {
    ok(db, "CREATE TEMP TABLE docs(title TEXT)");
    db.catalog.attach_database("attached", ":memory:").unwrap();
    ok(db, "CREATE TABLE attached.docs(title TEXT)");
    for owner in ["temp", "attached"] {
        db.create_fulltext_index("scratch", &format!("{owner}.docs"), &["title"]).unwrap();
        // A drop of a session index must never drop a namesake in main.
        db.create_fulltext_index("Search", &format!("{owner}.docs"), &["title"]).unwrap();
        db.drop_fulltext_index(&format!("{owner}.Search")).unwrap();
    }
}

#[test]
fn snapshots_restore_qualified_definitions_fields_and_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Database::new();
    ok(&mut db, "CREATE SCHEMA archive");
    ok(&mut db, "CREATE TABLE docs(title TEXT)");
    ok(&mut db, "INSERT INTO docs VALUES ('lemon')");
    db.create_fulltext_index("Search", "docs", &["title"]).unwrap();
    ok(&mut db, r#"CREATE TABLE archive.docs(title TEXT, "Full text" TEXT)"#);
    ok(&mut db, "INSERT INTO archive.docs VALUES ('green', 'pear pear'), ('pear', NULL)");
    db.create_fulltext_index("Search", "archive.docs", &["Full text", "title"]).unwrap();
    // A namesake of a different kind must stay in its own schema as well.
    ok(&mut db, r#"CREATE INDEX archive.by_field ON docs("Full text")"#);
    db.create_fulltext_index("by_field", "main.docs", &["title"]).unwrap();
    session_tables(&mut db);

    for loaded in snapshots(&db, dir.path()) {
        assert_index(&loaded, "archive", "Search", "docs", &["Full text", "title"]);
        assert_index(&loaded, "main", "by_field", "docs", &["title"]);
        assert!(loaded.index_exists("archive.by_field"));
        assert_index(&loaded, "main", "Search", "docs", &["title"]);
        assert_eq!(
            loaded.lookup_fulltext_index("archive.Search").unwrap().index().doc_freq("pear"),
            2
        );
        assert_eq!(
            loaded.lookup_fulltext_index("main.Search").unwrap().index().doc_freq("lemon"),
            1
        );
        assert!(loaded.get_fulltext_index_metadata("scratch").is_none());
        assert!(loaded.get_table("attached.docs").is_none());
    }
    let attached_file = dir.path().join("attached.sql");
    db.save_attached_schema_sql_dump("attached", &attached_file).unwrap();
    assert_index(&load_sql_dump(attached_file).unwrap(), "main", "scratch", "docs", &["title"]);
}

fn logged_db(dir: &Path) -> Database {
    let mut db = Database::new();
    db.enable_persistence(
        PersistenceEngine::new(dir.join("db.wal"), PersistenceConfig::default()).unwrap(),
    );
    db
}

fn reopen(db: &Database, dir: &Path) -> Database {
    db.sync_persistence().unwrap();
    RecoveryManager::new(dir.join("checkpoints")).with_wal(dir.join("db.wal")).recover().unwrap().0
}

fn wal_version(dir: &Path) -> u32 {
    WalHeader::read(&mut std::fs::File::open(dir.join("db.wal")).unwrap()).unwrap().version
}

#[test]
fn ordinary_snapshots_and_reopened_logs_stay_rollback_compatible() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut db = logged_db(path);
    ok(&mut db, "CREATE TABLE docs(body TEXT)");
    ok(&mut db, "INSERT INTO docs VALUES ('pear')");
    ok(&mut db, "CREATE INDEX by_body ON docs(body)");
    db.sync_persistence().unwrap();
    assert_eq!(wal_version(path), 8);
    drop(db);

    let wal = path.join("db.wal");
    let before = std::fs::read(&wal).unwrap();
    let (mut db, stats) =
        RecoveryManager::new(path.join("checkpoints")).with_wal(&wal).recover().unwrap();
    db.enable_persistence(
        PersistenceEngine::open_with_start_lsn(
            &wal,
            PersistenceConfig::default(),
            stats.last_lsn + 1,
        )
        .unwrap(),
    );
    db.sync_persistence().unwrap();
    assert_eq!(std::fs::read(&wal).unwrap(), before);
    ok(&mut db, "INSERT INTO docs VALUES ('green')");
    db.sync_persistence().unwrap();
    assert_eq!(wal_version(path), 8);
    assert!(std::fs::read(&wal).unwrap().starts_with(&before));

    session_tables(&mut db);
    let bytes = db.to_uncompressed_bytes().unwrap();
    assert_eq!(bytes[5], 21);
    let file = path.join("docs.vbsql");
    db.save_binary(&file).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    let loaded = Database::load_binary(&file).unwrap();
    assert_eq!(loaded.get_table("docs").unwrap().row_count(), 2);
    assert!(loaded.index_exists("by_body"));
}

#[test]
fn fulltext_promotes_on_first_definition_and_checkpoint_releases_old_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut db = logged_db(path);
    ok(&mut db, "CREATE TABLE docs(body TEXT)");
    ok(&mut db, "INSERT INTO docs VALUES ('pear')");
    db.sync_persistence().unwrap();
    let prefix = db.persistence_next_lsn().unwrap() - 1;
    assert_eq!(wal_version(path), 8);
    db.create_fulltext_index("search", "docs", &["body"]).unwrap();
    assert_index(&reopen(&db, path), "main", "search", "docs", &["body"]);
    assert_eq!(db.to_uncompressed_bytes().unwrap()[5], 22);
    assert_eq!(wal_version(path), 9);

    // A retained definition still requires v9 after compaction.
    db.truncate_persistence_wal(prefix, Some(0)).unwrap();
    assert_eq!(wal_version(path), 9);
    db.drop_fulltext_index("search").unwrap();
    let bytes = db.to_uncompressed_bytes().unwrap();
    assert_eq!(bytes[5], 21);
    db.sync_persistence().unwrap();
    let lsn = db.persistence_next_lsn().unwrap() - 1;
    CheckpointWriter::new(path.join("checkpoints"))
        .unwrap()
        .create_checkpoint(lsn, &bytes, 1)
        .unwrap();
    db.truncate_persistence_wal(lsn, Some(0)).unwrap();
    assert_eq!(wal_version(path), 8);

    ok(&mut db, "INSERT INTO docs VALUES ('green')");
    let loaded = reopen(&db, path);
    assert_eq!(loaded.get_table("docs").unwrap().row_count(), 2);
    assert!(loaded.get_fulltext_index_metadata("search").is_none());
    assert_eq!(wal_version(path), 8);
    db.create_fulltext_index("again", "docs", &["body"]).unwrap();
    assert_index(&reopen(&db, path), "main", "again", "docs", &["body"]);
    assert_eq!(wal_version(path), 9);
}

#[test]
fn append_only_custom_sink_recovers_every_acknowledged_batch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(path.join("db.wal"))
        .unwrap();
    let mut db = Database::new();
    db.enable_persistence(
        PersistenceEngine::with_writer(file, PersistenceConfig::default()).unwrap(),
    );
    ok(&mut db, "CREATE TABLE docs(body TEXT)");
    ok(&mut db, "INSERT INTO docs VALUES ('pear')");
    db.sync_persistence().unwrap();
    db.create_fulltext_index("search", "docs", &["body"]).unwrap();
    ok(&mut db, "INSERT INTO docs VALUES ('green')");
    db.sync_persistence().unwrap();
    let last_lsn = db.persistence_next_lsn().unwrap() - 1;
    drop(db);

    let (loaded, stats) = RecoveryManager::new(path.join("checkpoints"))
        .with_wal(path.join("db.wal"))
        .recover()
        .unwrap();
    assert_eq!(stats.last_lsn, last_lsn);
    assert_eq!(loaded.get_table("docs").unwrap().row_count(), 2);
    assert_index(&loaded, "main", "search", "docs", &["body"]);
    assert_eq!(loaded.lookup_fulltext_index("search").unwrap().index().doc_freq("green"), 1);
}

#[test]
fn schema_dependent_wal_and_compacted_tail_require_v9() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut db = logged_db(path);
    ok(&mut db, "CREATE TABLE docs(body TEXT)");
    ok(&mut db, "INSERT INTO docs VALUES ('main')");
    db.sync_persistence().unwrap();
    assert_eq!(wal_version(path), 8);
    ok(&mut db, "CREATE SCHEMA archive");
    ok(&mut db, "CREATE TABLE archive.docs(body TEXT)");
    db.sync_persistence().unwrap();
    assert_eq!(wal_version(path), 9);
    let lsn = db.persistence_next_lsn().unwrap() - 1;
    CheckpointWriter::new(path.join("checkpoints"))
        .unwrap()
        .create_checkpoint(lsn, &db.to_uncompressed_bytes().unwrap(), 2)
        .unwrap();
    ok(&mut db, "INSERT INTO archive.docs VALUES ('archive')");
    db.sync_persistence().unwrap();

    let verify = |db: Database| {
        for owner in ["main", "archive"] {
            let table = db.get_table(&format!("{owner}.docs")).unwrap();
            assert_eq!(table.row_count(), 1);
            assert_eq!(
                table.scan_live().next().unwrap().1.values[0],
                SqlValue::Varchar(owner.into())
            );
        }
    };
    verify(
        RecoveryManager::new(path.join("no-checkpoints"))
            .with_wal(path.join("db.wal"))
            .recover()
            .unwrap()
            .0,
    );
    db.truncate_persistence_wal(lsn, Some(0)).unwrap();
    assert_eq!(wal_version(path), 9, "only the non-main insert remains");
    verify(reopen(&db, path));
}

#[test]
fn reopening_legacy_v8_frames_promotes_only_the_header_when_needed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut db = logged_db(path);
    ok(&mut db, "CREATE SCHEMA archive");
    ok(&mut db, "CREATE TABLE archive.docs(body TEXT)");
    ok(&mut db, "INSERT INTO archive.docs VALUES ('pear')");
    db.sync_persistence().unwrap();
    drop(db);

    // The previous writer used the identical frame layout for these operations.
    let wal = path.join("db.wal");
    let bytes = std::fs::read(&wal).unwrap();
    let mut legacy = bytes.clone();
    legacy[4..8].copy_from_slice(&8_u32.to_le_bytes());
    std::fs::write(&wal, legacy).unwrap();
    let engine = PersistenceEngine::new(&wal, PersistenceConfig::default()).unwrap();
    engine.sync().unwrap();
    assert_eq!(std::fs::read(&wal).unwrap(), bytes);
}

#[test]
fn downgrade_from_qualified_checkpoint_and_fulltext_wal_via_sql_dump() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut db = logged_db(path);
    ok(&mut db, "CREATE SCHEMA archive");
    ok(&mut db, "CREATE TABLE docs(body TEXT)");
    ok(&mut db, "CREATE TABLE archive.docs(body TEXT)");
    assert_eq!(db.to_uncompressed_bytes().unwrap()[5], 22, "qualified owners need v22");
    ok(&mut db, "INSERT INTO docs(rowid, body) VALUES (41, 'green\npear\r\n-- quoted\n尾')");
    db.create_fulltext_index("search", "archive.docs", &["body"]).unwrap();
    db.sync_persistence().unwrap();
    let lsn = db.persistence_next_lsn().unwrap() - 1;
    let bytes = db.to_uncompressed_bytes().unwrap();
    assert_eq!(bytes[5], 22);
    CheckpointWriter::new(path.join("checkpoints"))
        .unwrap()
        .create_checkpoint(lsn, &bytes, 1)
        .unwrap();
    db.truncate_persistence_wal(lsn, Some(0)).unwrap();
    ok(&mut db, "INSERT INTO docs(rowid, body) VALUES (97, 'later')");
    ok(&mut db, "INSERT INTO archive.docs(rowid, body) VALUES (73, 'green')");
    ok(&mut db, "ALTER TABLE archive.docs RENAME COLUMN body TO title");
    let recovered = reopen(&db, path);
    assert_eq!(wal_version(path), 9, "ALTER table images carry the definition");
    assert_index(&recovered, "archive", "search", "docs", &["title"]);

    let dump = path.join("rollback.sql");
    recovered.save_rollback_sql_dump(&dump).unwrap();
    let sql = std::fs::read_to_string(&dump).unwrap();
    assert!(!sql.contains("CREATE FULLTEXT INDEX"));
    for line in sql.lines().filter(|line| line.starts_with("INSERT INTO ")) {
        assert!(line.ends_with(");"), "the legacy reader strips literal line breaks: {line}");
    }
    let rolled_back = load_sql_dump(dump).unwrap();
    let rows = |db: &Database, name: &str| {
        let table = db.get_table(name).unwrap();
        table
            .scan_live()
            .map(|(pos, row)| (table.effective_rowid_at(pos).unwrap(), row.values[0].clone()))
            .collect::<Vec<_>>()
    };
    let expected_main = vec![
        (41, SqlValue::Varchar("green\npear\r\n-- quoted\n尾".into())),
        (97, SqlValue::Varchar("later".into())),
    ];
    for db in [&recovered, &rolled_back] {
        assert_eq!(rows(db, "main.docs"), expected_main);
        assert_eq!(rows(db, "archive.docs"), [(73, SqlValue::Varchar("green".into()))]);
    }
    assert_index(&recovered, "archive", "search", "docs", &["title"]);
}

#[test]
fn rollback_export_preserves_non_main_autoincrement_high_water_mark() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut db = logged_db(path);
    ok(&mut db, "CREATE SCHEMA archive");
    ok(&mut db, "CREATE TABLE archive.docs(id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT)");
    db.create_fulltext_index("search", "archive.docs", &["body"]).unwrap();
    ok(&mut db, "INSERT INTO archive.docs VALUES (1, 'green'), (99, 'pear')");
    db.sync_persistence().unwrap();
    let lsn = db.persistence_next_lsn().unwrap() - 1;
    CheckpointWriter::new(path.join("checkpoints"))
        .unwrap()
        .create_checkpoint(lsn, &db.to_uncompressed_bytes().unwrap(), 1)
        .unwrap();
    db.truncate_persistence_wal(lsn, Some(0)).unwrap();
    ok(&mut db, "DELETE FROM archive.docs WHERE id = 99");

    let mut recovered = reopen(&db, path);
    let dump = path.join("rollback.sql");
    recovered.save_rollback_sql_dump(&dump).unwrap();
    let mut rolled_back = load_sql_dump(&dump).unwrap();
    for db in [&mut recovered, &mut rolled_back] {
        assert!(db.get_table("archive.docs").unwrap().schema.is_autoincrement);
        ok(db, "INSERT INTO archive.docs(body) VALUES ('ripe')");
        let table = db.get_table("archive.docs").unwrap();
        let ids = table.scan_live().map(|(_, row)| row.values[0].clone()).collect::<Vec<_>>();
        assert_eq!(ids, [SqlValue::Integer(1), SqlValue::Integer(100)]);
    }
}

#[test]
fn rollback_export_rejects_ddl_that_the_previous_splitter_would_change() {
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("rollback.sql");
    std::fs::write(&dump, "previous dump").unwrap();
    for (owner, default) in
        [("main", "green\npear"), ("archive", "green\r\npear"), ("main", "pear \\")]
    {
        let mut db = Database::new();
        ok(&mut db, "CREATE SCHEMA archive");
        let sql = format!("CREATE TABLE {owner}.docs(body TEXT DEFAULT '{default}')");
        let Statement::CreateTable(stmt) = Parser::parse_sql(&sql).unwrap() else {
            panic!("expected CREATE TABLE");
        };
        CreateTableExecutor::execute_with_source(&stmt, &mut db, Some(&sql)).unwrap();
        db.create_fulltext_index("search", &format!("{owner}.docs"), &["body"]).unwrap();
        let error = db.save_rollback_sql_dump(&dump).unwrap_err().to_string();
        assert!(error.contains("rollback DDL"), "{error}");
        assert_eq!(std::fs::read_to_string(&dump).unwrap(), "previous dump");

        let current = dir.path().join("current.sql");
        db.save_sql_dump(&current).unwrap();
        let mut loaded = load_sql_dump(&current).unwrap();
        ok(&mut loaded, &format!("INSERT INTO {owner}.docs DEFAULT VALUES"));
        let table = loaded.get_table(&format!("{owner}.docs")).unwrap();
        assert_eq!(table.get_row(0).unwrap().values[0], SqlValue::Varchar(default.into()));
    }

    let mut db = Database::new();
    let sql = r"CREATE TABLE notes(body TEXT DEFAULT 'C:\folder\\')";
    let Statement::CreateTable(stmt) = Parser::parse_sql(sql).unwrap() else {
        panic!("expected CREATE TABLE");
    };
    CreateTableExecutor::execute_with_source(&stmt, &mut db, Some(sql)).unwrap();
    db.save_rollback_sql_dump(&dump).unwrap();
    let mut loaded = load_sql_dump(&dump).unwrap();
    ok(&mut loaded, "INSERT INTO notes DEFAULT VALUES");
    assert_eq!(
        loaded.get_table("notes").unwrap().get_row(0).unwrap().values[0],
        SqlValue::Varchar(r"C:\folder\\".into())
    );
}

#[test]
fn rollback_export_respects_declared_and_shadowed_rowid_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("rollback.sql");
    let mut db = Database::new();
    ok(&mut db, "CREATE TABLE shadow(rowid TEXT, _rowid_ TEXT)");
    ok(&mut db, "INSERT INTO shadow(oid, rowid, _rowid_) VALUES (-7, 'a', 'b')");
    ok(&mut db, "CREATE TABLE keyed(id INTEGER PRIMARY KEY, body TEXT)");
    ok(&mut db, "INSERT INTO keyed VALUES (81, 'c')");
    ok(&mut db, "CREATE TABLE natural(body TEXT PRIMARY KEY) WITHOUT ROWID");
    ok(&mut db, "INSERT INTO natural VALUES ('d')");
    db.save_rollback_sql_dump(&dump).unwrap();
    let loaded = load_sql_dump(&dump).unwrap();
    for name in ["shadow", "keyed", "natural"] {
        let actual = loaded.get_table(name).unwrap();
        let expected = db.get_table(name).unwrap();
        assert_eq!(actual.get_row(0).unwrap().values, expected.get_row(0).unwrap().values);
        assert_eq!(actual.effective_rowid_at(0), expected.effective_rowid_at(0));
    }

    // With every alias shadowed, a sparse hidden rowid cannot be set in SQL.
    let before = std::fs::read(&dump).unwrap();
    ok(&mut db, "CREATE TABLE hidden(rowid INT, oid INT, _rowid_ INT)");
    ok(&mut db, "INSERT INTO hidden VALUES (1, 2, 3), (4, 5, 6)");
    ok(&mut db, "DELETE FROM hidden WHERE oid = 2");
    assert!(db.save_rollback_sql_dump(&dump).unwrap_err().to_string().contains("shadowed"));
    assert_eq!(std::fs::read(&dump).unwrap(), before);
}

#[test]
fn committed_rows_and_definitions_survive_with_and_without_checkpoint() {
    for checkpoint in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut db = logged_db(dir.path());
        ok(&mut db, "CREATE SCHEMA archive");
        ok(&mut db, "CREATE TABLE archive.docs(id INTEGER, title TEXT, body TEXT)");
        ok(&mut db, "INSERT INTO archive.docs VALUES (1,'pear',NULL), (2,'ripe','banana')");
        ok(&mut db, "BEGIN");
        db.create_fulltext_index("Search", "archive.docs", &["title"]).unwrap();
        db.drop_fulltext_index("archive.Search").unwrap();
        db.create_fulltext_index("Search", "archive.docs", &["body", "title"]).unwrap();
        ok(&mut db, "COMMIT");
        if checkpoint {
            db.sync_persistence().unwrap();
            let lsn = db.persistence_next_lsn().unwrap() - 1;
            CheckpointWriter::new(dir.path().join("checkpoints"))
                .unwrap()
                .create_checkpoint(lsn, &db.to_uncompressed_bytes().unwrap(), 1)
                .unwrap();
            db.truncate_persistence_wal(lsn, Some(0)).unwrap();
        }
        assert_index(&reopen(&db, dir.path()), "archive", "Search", "docs", &["body", "title"]);
        db.catalog.set_current_schema("archive").unwrap();
        ok(&mut db, "BEGIN");
        ok(&mut db, "UPDATE archive.docs SET body = 'green' WHERE id = 1");
        ok(&mut db, "DELETE FROM archive.docs WHERE id = 2");
        ok(&mut db, "INSERT INTO archive.docs VALUES (3,'pear','green green')");
        ok(&mut db, "COMMIT");

        // Explicit rollback and a crash with an open transaction both leave
        // the last committed definition and corpus in place.
        for rollback in [true, false] {
            ok(&mut db, "BEGIN");
            ok(&mut db, "DELETE FROM archive.docs");
            db.drop_fulltext_index("archive.Search").unwrap();
            db.create_fulltext_index("aborted", "archive.docs", &["body"]).unwrap();
            if rollback {
                ok(&mut db, "ROLLBACK");
            }
            let loaded = reopen(&db, dir.path());
            assert_index(&loaded, "archive", "Search", "docs", &["body", "title"]);
            let search = loaded.lookup_fulltext_index("archive.Search").unwrap();
            assert_eq!(search.index().doc_count(), 2);
            assert_eq!(search.index().doc_freq("green"), 2);
            assert_eq!(search.index().doc_freq("banana"), 0);
            assert!(loaded.get_fulltext_index_metadata("archive.aborted").is_none());
        }
    }
}

#[test]
fn wal_replays_renames_unreadable_fields_and_table_drop() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = logged_db(dir.path());
    ok(&mut db, "CREATE TABLE docs(title TEXT, body TEXT)");
    ok(&mut db, "INSERT INTO docs VALUES ('green', 'pear')");
    db.create_fulltext_index("Search", "docs", &["title", "body"]).unwrap();
    session_tables(&mut db);
    let loaded = reopen(&db, dir.path());
    assert_index(&loaded, "main", "Search", "docs", &["title", "body"]);
    assert!(loaded.get_fulltext_index_metadata("scratch").is_none());
    ok(&mut db, "ALTER TABLE main.docs RENAME TO articles");
    ok(&mut db, "ALTER TABLE articles RENAME COLUMN body TO content");
    let loaded = reopen(&db, dir.path());
    assert_index(&loaded, "main", "Search", "articles", &["title", "content"]);
    assert_eq!(loaded.lookup_fulltext_index("Search").unwrap().index().doc_freq("pear"), 1);
    ok(&mut db, "ALTER TABLE articles DROP COLUMN content");
    let mut copies = snapshots(&db, dir.path());
    copies.push(reopen(&db, dir.path()));
    for loaded in copies {
        assert_eq!(
            loaded.get_fulltext_index_metadata("Search").unwrap().columns,
            ["title", "content"]
        );
        assert!(matches!(
            loaded.lookup_fulltext_index("Search"),
            Err(StorageError::ColumnNotFound { .. })
        ));
    }
    ok(&mut db, "DROP TABLE articles");
    assert!(reopen(&db, dir.path()).get_fulltext_index_metadata("Search").is_none());
}

#[test]
fn standalone_wal_drop_and_wrong_json_kind() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = logged_db(dir.path());
    ok(&mut db, "CREATE TABLE docs(body TEXT)");
    db.create_fulltext_index("idx", "docs", &["body"]).unwrap();
    let json = dir.path().join("db.json");
    db.save_json(&json).unwrap();
    let mut dump: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json).unwrap()).unwrap();
    for wrong_kind in ["unknown", "btree"] {
        dump["indexes"][0]["kind"] = wrong_kind.into();
        std::fs::write(&json, dump.to_string()).unwrap();
        assert!(Database::load_json(&json).is_err());
    }
    db.drop_fulltext_index("idx").unwrap();
    let loaded = reopen(&db, dir.path());
    assert!(loaded.get_fulltext_index_metadata("idx").is_none());
    assert!(!loaded.index_exists("idx"));
}

#[test]
fn malformed_sql_dump_definitions_fail_during_load() {
    let file = tempfile::NamedTempFile::new().unwrap();
    for sql in [
        "CREATE FULLTEXT INDEX idx ON docs (body DESC)",
        "CREATE FULLTEXT INDEX idx ON docs (lower(body))",
        "CREATE FULLTEXT INDEX idx ON docs (body) WHERE body IS NOT NULL",
    ] {
        std::fs::write(file.path(), format!("CREATE TABLE docs(body TEXT);\n{sql};")).unwrap();
        assert!(load_sql_dump(file.path()).is_err(), "{sql}");
    }
}

#[test]
fn committed_full_table_clears_are_logged() {
    for (statement, checkpoint) in
        [("DELETE FROM docs", false), ("DELETE FROM docs", true), ("TRUNCATE TABLE docs", false)]
    {
        let dir = tempfile::tempdir().unwrap();
        let mut db = logged_db(dir.path());
        ok(&mut db, "CREATE TABLE docs(body TEXT)");
        db.create_fulltext_index("Search", "docs", &["body"]).unwrap();
        ok(&mut db, "INSERT INTO docs VALUES ('pear')");
        if checkpoint {
            db.sync_persistence().unwrap();
            let lsn = db.persistence_next_lsn().unwrap() - 1;
            CheckpointWriter::new(dir.path().join("checkpoints"))
                .unwrap()
                .create_checkpoint(lsn, &db.to_uncompressed_bytes().unwrap(), 1)
                .unwrap();
            db.truncate_persistence_wal(lsn, Some(0)).unwrap();
        }
        ok(&mut db, "BEGIN");
        ok(&mut db, statement);
        ok(&mut db, "COMMIT");
        let loaded = reopen(&db, dir.path());
        assert_eq!(loaded.get_table("docs").unwrap().scan_live().count(), 0, "{statement}");
        assert_index(&loaded, "main", "Search", "docs", &["body"]);
    }
}

#[test]
fn rejected_empty_wal_image_leaves_rows_and_indexes_intact() {
    for statement in ["DELETE FROM docs", "TRUNCATE TABLE docs"] {
        for in_transaction in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = logged_db(dir.path());
            ok(&mut db, "CREATE TABLE docs(id INTEGER, body TEXT)");
            ok(&mut db, "CREATE INDEX by_id ON docs(id)");
            db.create_fulltext_index("search", "docs", &["body"]).unwrap();
            ok(&mut db, "INSERT INTO docs VALUES (1, 'pear')");
            if in_transaction {
                ok(&mut db, "BEGIN");
                ok(&mut db, "INSERT INTO docs VALUES (2, 'pear')");
            }
            let count = if in_transaction { 2 } else { 1 };
            assert_eq!(db.lookup_fulltext_index("search").unwrap().index().doc_freq("pear"), count);
            db.set_wal_image_size_limit_for_testing(1);
            let error = super::run(&mut db, statement).unwrap_err();
            assert!(error.contains("cannot log the change"), "{statement}: {error}");

            let assert_unchanged = |db: &Database| {
                let table = db.get_table("docs").unwrap();
                assert_eq!(table.row_count(), count, "{statement}");
                let Some(IndexData::InMemory { data }) = db.get_index_data("by_id") else {
                    panic!("missing B-tree body");
                };
                assert_eq!(data.len(), count);
                assert_eq!(
                    db.lookup_fulltext_index("search").unwrap().index().doc_freq("pear"),
                    count
                );
            };
            assert_unchanged(&db);
            if in_transaction {
                ok(&mut db, "COMMIT");
            }
            assert_unchanged(&reopen(&db, dir.path()));
        }
    }
}

#[test]
fn wal_clear_preserves_index_owners_when_table_names_contain_dots() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = logged_db(dir.path());
    ok(&mut db, "CREATE TABLE docs(body TEXT)");
    ok(&mut db, r#"CREATE TABLE main."archive.docs"(body TEXT)"#);
    ok(&mut db, "CREATE INDEX by_body ON docs(body)");
    ok(&mut db, r#"CREATE INDEX dotted ON main."archive.docs"(body)"#);
    db.create_fulltext_index("search", "main.archive.docs", &["body"]).unwrap();
    ok(&mut db, "INSERT INTO docs VALUES ('keep')");
    ok(&mut db, r#"INSERT INTO main."archive.docs" VALUES ('pear')"#);
    TruncateTableExecutor::execute(
        &TruncateTableStmt {
            table_names: vec!["main.archive.docs".into()],
            if_exists: false,
            cascade: None,
        },
        &mut db,
    )
    .unwrap();

    let loaded = reopen(&db, dir.path());
    assert_index(&loaded, "main", "search", "archive.docs", &["body"]);
    assert_eq!(loaded.lookup_fulltext_index("main.search").unwrap().index().doc_freq("pear"), 0);
    for (name, table, rows) in [("by_body", "docs", 1), ("dotted", "archive.docs", 0)] {
        assert_eq!(loaded.get_index(name).unwrap().table_name, table);
        let Some(IndexData::InMemory { data }) = loaded.get_index_data(name) else {
            panic!("{name} has no in-memory body");
        };
        assert_eq!(data.len(), rows);
    }
}

#[test]
fn direct_delete_replays_in_its_own_schema() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = logged_db(dir.path());
    ok(&mut db, "CREATE SCHEMA archive");
    for table in ["docs", "archive.docs"] {
        ok(&mut db, &format!("CREATE TABLE {table}(id INTEGER PRIMARY KEY AUTOINCREMENT)"));
        ok(&mut db, &format!("INSERT INTO {table} VALUES (7)"));
    }
    ok(&mut db, "DROP TABLE archive.docs");
    let sequence_rows =
        |db: &Database| db.get_table("main.sqlite_sequence").unwrap().scan_live().count();
    assert_eq!(sequence_rows(&db), 1);
    assert_eq!(sequence_rows(&reopen(&db, dir.path())), 1);
}

#[test]
fn direct_delete_removes_one_row_and_maintains_only_the_resolved_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = logged_db(dir.path());
    ok(&mut db, "CREATE SCHEMA archive");
    for schema in ["main", "archive"] {
        ok(&mut db, &format!("CREATE TABLE {schema}.docs(id INTEGER)"));
        ok(&mut db, &format!("CREATE INDEX {schema}.by_id ON docs(id)"));
        ok(&mut db, &format!("INSERT INTO {schema}.docs VALUES (21), (42)"));
    }
    assert!(db.delete_row_matching("archive.docs", |_| true).unwrap());
    let recovered = reopen(&db, dir.path());
    for db in [&db, &recovered] {
        for (owner, count) in [("main", 2), ("archive", 1)] {
            let table = db.get_table(&format!("{owner}.docs")).unwrap();
            let Some(IndexData::InMemory { data }) = db.get_index_data(&format!("{owner}.by_id"))
            else {
                panic!("{owner}");
            };
            assert_eq!(table.row_count(), count);
            assert_eq!(data.len(), count);
            let indices: Vec<_> = data.values().flatten().copied().collect();
            assert_eq!(indices, table.scan_live().map(|(i, _)| i).collect::<Vec<_>>());
        }
        assert_eq!(
            db.get_table("archive.docs").unwrap().scan_live().next().unwrap().1.values[0],
            SqlValue::Integer(42)
        );
    }
}

#[test]
fn snapshots_keep_index_owners_and_dotted_table_names() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Database::new();
    ok(&mut db, "CREATE SCHEMA archive");
    ok(&mut db, "CREATE TABLE docs(id INTEGER, body TEXT)");
    ok(&mut db, "CREATE TABLE archive.docs(id INTEGER, body TEXT)");
    ok(&mut db, "INSERT INTO main.docs VALUES (10, 'a')");
    ok(&mut db, "INSERT INTO archive.docs VALUES (20, 'b')");
    ok(&mut db, "CREATE INDEX main.by_body ON docs(body)");
    ok(&mut db, "CREATE INDEX archive.by_body ON docs(body)");
    ok(&mut db, "CREATE INDEX archive.by_id ON docs(id) WHERE id > 0");
    ok(&mut db, r#"CREATE TABLE main."archive.docs"(body TEXT)"#);
    ok(&mut db, r#"INSERT INTO main."archive.docs" VALUES ('pear')"#);
    ok(&mut db, r#"CREATE INDEX dotted ON main."archive.docs"(body)"#);
    let columns = db.get_index("dotted").unwrap().columns.clone();
    db.create_index("direct_dotted".into(), "main.archive.docs".into(), false, columns).unwrap();
    db.create_fulltext_index("Search", "main.archive.docs", &["body"]).unwrap();

    for mut loaded in snapshots(&db, dir.path()) {
        assert!(rebuild_pending_expression_indexes(&mut loaded).unwrap().is_empty());
        for name in ["main.by_body", "archive.by_body"] {
            let (owner, bare) = name.split_once('.').unwrap();
            let index = loaded.get_index(name).unwrap();
            assert_eq!((index.schema.as_str(), index.index_name.as_str()), (owner, bare));
        }
        for name in ["dotted", "direct_dotted"] {
            assert_eq!(loaded.get_index(name).unwrap().table_name, "archive.docs");
        }
        assert_index(&loaded, "main", "Search", "archive.docs", &["body"]);
        assert_eq!(
            loaded.lookup_fulltext_index("main.Search").unwrap().index().doc_freq("pear"),
            1
        );

        let Some(IndexData::InMemory { data }) = loaded.get_index_data("archive.by_id") else {
            panic!("archive.by_id has no in-memory body");
        };
        let keys: Vec<_> = data.keys().map(|k| &k[0]).collect();
        assert!(
            matches!(keys.as_slice(), [SqlValue::Integer(20)] | [SqlValue::Double(20.0)]),
            "{keys:?}"
        );
    }
}

#[test]
fn direct_and_dotted_index_owners_survive_snapshot_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Database::new();
    ok(&mut db, "CREATE TABLE docs(id INTEGER, body TEXT)");
    ok(&mut db, r#"CREATE TABLE main."main.docs"(id INTEGER, body TEXT)"#);
    ok(&mut db, "INSERT INTO docs VALUES (10, 'ordinary')");
    ok(&mut db, r#"INSERT INTO main."main.docs" VALUES (20, 'dotted')"#);
    let column =
        vibesql_ast::IndexColumn::new_column("id".into(), vibesql_ast::OrderDirection::Asc);
    db.create_index("ordinary".into(), "main.docs".into(), false, vec![column.clone()]).unwrap();
    db.create_index_for_table(
        "literal".into(),
        "main.docs".into(),
        "main.main.docs",
        false,
        vec![column],
    )
    .unwrap();
    let verify = |db: &Database| {
        for (index, key) in [("ordinary", 10), ("literal", 20)] {
            let Some(IndexData::InMemory { data }) = db.get_index_data(index) else {
                panic!("{index}");
            };
            assert_eq!(data.len(), 1, "{index}");
            let value = &data.keys().next().unwrap()[0];
            assert!(
                matches!(value, SqlValue::Integer(n) if *n == key)
                    || matches!(value, SqlValue::Double(n) if *n == key as f64),
                "{index}: {value:?}"
            );
        }
    };
    verify(&db);
    for fulltext in [false, true] {
        if fulltext {
            db.create_fulltext_index("search", "main.docs", &["body"]).unwrap();
        }
        assert_eq!(db.to_uncompressed_bytes().unwrap()[5], 22);
        for loaded in snapshots(&db, dir.path()) {
            verify(&loaded);
        }
    }
}

#[test]
fn sql_dump_preserves_captured_ddl_for_dotted_tables() {
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("db.sql");
    let mut db = Database::new();
    ok(&mut db, "CREATE SCHEMA archive");
    ok(&mut db, "CREATE TABLE archive.docs(body TEXT)");
    let table_sql =
        r#"CREATE TABLE IF NOT EXISTS main."archive.docs" ( body TEXT PRIMARY KEY ) WITHOUT ROWID"#;
    let Statement::CreateTable(table) = Parser::parse_sql(table_sql).unwrap() else {
        panic!("expected CREATE TABLE");
    };
    CreateTableExecutor::execute_with_source(&table, &mut db, Some(table_sql)).unwrap();
    for index_sql in [
        r#"CREATE INDEX main.dotted ON "archive.docs" ( body )"#,
        r#"CREATE INDEX qualified ON main."archive.docs" ( body )"#,
    ] {
        let Statement::CreateIndex(index) = Parser::parse_sql(index_sql).unwrap() else {
            panic!("expected CREATE INDEX");
        };
        CreateIndexExecutor::execute_with_source(&index, &mut db, Some(index_sql)).unwrap();
    }
    ok(&mut db, r#"INSERT INTO main."archive.docs" VALUES ('pear')"#);
    db.create_fulltext_index("search", "main.archive.docs", &["body"]).unwrap();

    for _ in 0..2 {
        db.save_sql_dump(&dump).unwrap();
        db = load_sql_dump(&dump).unwrap();
        let table = db.get_table("main.archive.docs").unwrap();
        assert_eq!(
            table.schema.sql_source.as_deref(),
            Some(
                r#"CREATE TABLE IF NOT EXISTS "archive.docs" ( body TEXT PRIMARY KEY ) WITHOUT ROWID"#
            )
        );
        for (name, sql) in [
            ("dotted", r#"CREATE INDEX dotted ON "archive.docs" ( body )"#),
            ("qualified", r#"CREATE INDEX qualified ON main."archive.docs" ( body )"#),
        ] {
            let index = db.catalog.get_index("main.archive.docs", name).unwrap();
            assert_eq!(index.sql_source.as_deref(), Some(sql));
        }
        assert_eq!(db.lookup_fulltext_index("main.search").unwrap().index().doc_freq("pear"), 1);
    }
}

#[test]
fn snapshots_keep_clob_and_multiline_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Database::new();
    ok(&mut db, "CREATE TABLE docs(body CLOB)");
    let body = "green\npear\r\n\n-- not a comment\r\nquoted \\' tail \\";
    ok(&mut db, "CREATE TABLE notes(body TEXT)");
    ok(&mut db, "INSERT INTO docs VALUES ('pear')");
    ok(&mut db, &format!("INSERT INTO notes VALUES ('{}')", body.replace('\'', "''")));
    db.create_fulltext_index("Search", "docs", &["body"]).unwrap();
    db.create_fulltext_index("two\n\n--lines", "notes", &["body"]).unwrap();

    for loaded in snapshots(&db, dir.path()) {
        assert_index(&loaded, "main", "Search", "docs", &["body"]);
        assert_index(&loaded, "main", "two\n\n--lines", "notes", &["body"]);
        let notes = loaded.get_table("notes").unwrap();
        let (_, row) = notes.scan_live().next().unwrap();
        assert_eq!(row.values[0], SqlValue::Varchar(body.into()));
    }
}

#[test]
fn json_snapshots_preserve_blob_values_and_pre_export_postings() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Database::new();
    ok(&mut db, "CREATE TABLE docs(body TEXT)");
    ok(&mut db, "INSERT INTO docs VALUES (X'70656172'), ('pear'), ('x''1234'''), (X'1234'), (X''), (X'FF80')");
    db.create_fulltext_index("search", "docs", &["body"]).unwrap();
    let before = db.lookup_fulltext_index("search").unwrap();
    assert_eq!(before.index().doc_freq("70656172"), 0);
    assert_eq!(before.index().doc_freq("pear"), 1);
    assert_eq!(before.index().doc_freq("1234"), 1);
    let json = dir.path().join("db.json");
    db.save_json(&json).unwrap();
    let loaded = Database::load_json(&json).unwrap();
    let rows = |db: &Database| {
        db.get_table("docs")
            .unwrap()
            .scan_live()
            .map(|(_, row)| row.values[0].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(rows(&loaded), rows(&db));
    assert_eq!(rows(&loaded)[0], SqlValue::Blob(b"pear".to_vec()));
    let after = loaded.lookup_fulltext_index("search").unwrap();
    assert_eq!(**after.index(), **before.index());
    assert_eq!(after.index().doc_freq("70656172"), 0);

    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json).unwrap()).unwrap();
    let value = &mut document["tables"][0]["rows"][0]["body"];
    assert_eq!(*value, serde_json::json!({ "blob": "70656172" }));
    *value = serde_json::json!({ "blob": "7Q" });
    std::fs::write(&json, serde_json::to_vec(&document).unwrap()).unwrap();
    assert!(Database::load_json(&json).unwrap_err().to_string().contains("Invalid JSON blob"));
}
