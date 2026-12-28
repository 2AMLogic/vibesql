//! Full-text postings stay current through the SQL write paths (#6797).
//!
//! The index is registered through the experimental storage API (SQL
//! `CREATE FULLTEXT INDEX` is still unsupported) and mutated with SQL. After
//! every statement the maintained body must equal a fresh corpus over the live
//! rows.

use vibesql_ast::Statement;
use vibesql_executor::{
    AlterTableExecutor, BeginTransactionExecutor, CommitExecutor, CreateIndexExecutor,
    CreateTableExecutor, DeleteExecutor, DropTableExecutor, InsertExecutor,
    ReleaseSavepointExecutor, RollbackExecutor, RollbackToSavepointExecutor, SavepointExecutor,
    TruncateTableExecutor, UpdateExecutor,
};
use vibesql_parser::Parser;
use vibesql_storage::{database::indexes::fulltext::FulltextIndex, Database};
use vibesql_types::SqlValue;

fn run(db: &mut Database, sql: &str) -> Result<(), String> {
    let stmt = Parser::parse_sql(sql).map_err(|e| format!("parse error: {e:?}"))?;
    let result = match stmt {
        Statement::CreateTable(s) => CreateTableExecutor::execute(&s, db).map(drop),
        Statement::CreateIndex(s) => CreateIndexExecutor::execute(&s, db).map(drop),
        Statement::Insert(s) => InsertExecutor::execute(db, &s).map(drop),
        Statement::Update(s) => UpdateExecutor::execute(&s, db).map(drop),
        Statement::Delete(s) => DeleteExecutor::execute(&s, db).map(drop),
        Statement::TruncateTable(s) => TruncateTableExecutor::execute(&s, db).map(drop),
        Statement::AlterTable(s) => AlterTableExecutor::execute(&s, db).map(drop),
        Statement::DropTable(s) => DropTableExecutor::execute(&s, db).map(drop),
        other => {
            return match other {
                Statement::BeginTransaction(s) => BeginTransactionExecutor::execute(&s, db),
                Statement::Commit(s) => CommitExecutor::execute(&s, db),
                Statement::Rollback(s) => RollbackExecutor::execute(&s, db),
                Statement::Savepoint(s) => SavepointExecutor::execute(&s, db),
                Statement::RollbackToSavepoint(s) => RollbackToSavepointExecutor::execute(&s, db),
                Statement::ReleaseSavepoint(s) => ReleaseSavepointExecutor::execute(&s, db),
                other => panic!("unsupported statement in test helper: {other:?}"),
            }
            .map(drop)
            .map_err(|e| e.to_string())
        }
    };
    result.map_err(|e| e.to_string())
}

fn ok(db: &mut Database, sql: &str) {
    run(db, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The maintained body equals a fresh corpus over the live rows of `table`,
/// whose columns 1 and 2 are the indexed ones.
fn assert_current(db: &Database, table: &str) {
    let lookup = db.lookup_fulltext_index("search").unwrap();
    let table = db.get_table(table).unwrap();
    let oracle = FulltextIndex::from_documents(table.scan_live().map(|(position, row)| {
        let fields: Vec<String> = [1usize, 2]
            .iter()
            .filter_map(|&c| match &row.values[c] {
                SqlValue::Varchar(s) => Some(s.to_string()),
                _ => None,
            })
            .collect();
        (position as u64, fields)
    }));
    assert_eq!(**lookup.index(), oracle);
    lookup.index().validate().unwrap();
    for id in lookup.index().doc_ids() {
        assert_eq!(lookup.row(id), table.get_row(id as usize));
    }
}

fn doc_freq(db: &Database, term: &str) -> usize {
    db.lookup_fulltext_index("search").unwrap().index().doc_freq(term)
}

/// Run each statement, reading the index (so a body exists to go stale)
/// before and checking it after.
fn check_each(db: &mut Database, table: &str, statements: &[&str]) {
    for sql in statements {
        assert_current(db, table);
        ok(db, sql);
        assert_current(db, table);
    }
}

fn setup() -> Database {
    let mut db = Database::new();
    db.set_foreign_keys_enabled(true);
    ok(
        &mut db,
        "CREATE TABLE docs (id INTEGER PRIMARY KEY, title TEXT, body TEXT, views INTEGER, \
         slug TEXT UNIQUE)",
    );
    ok(
        &mut db,
        "INSERT INTO docs VALUES (1,'apple','apple pie',0,'a'), (2,'banana',NULL,0,'b'), \
         (3,'cherry','tart',0,'c'), (4,'damson','jam',0,'d'), (5,'elder','wine',0,'e'), \
         (6,'feijoa','chutney',0,'f')",
    );
    db.create_fulltext_index("search", "docs", &["title", "body"]).unwrap();
    db
}

#[test]
fn insert_update_delete_and_upsert_paths() {
    let mut db = setup();
    check_each(
        &mut db,
        "docs",
        &[
            "INSERT INTO docs VALUES (7,'guava','jelly',0,'g')",
            "DELETE FROM docs WHERE id = 3",
            // Insert while the deleted slot is still in place.
            "INSERT INTO docs VALUES (8,'quince','paste',0,'h')",
            "UPDATE docs SET body = 'crumble' WHERE id = 1",
            "UPDATE docs SET views = 5 WHERE id = 1",
            "UPDATE docs SET title = 'kiwi' WHERE views = 5",
            "INSERT INTO docs VALUES (2,'lychee','syrup',0,'b') \
             ON CONFLICT(id) DO UPDATE SET title = 'mango'",
            "INSERT INTO docs VALUES (4,'nectarine','x',0,'d') \
             ON DUPLICATE KEY UPDATE title = 'olive'",
            "INSERT OR REPLACE INTO docs VALUES (5,'papaya','salad',0,'e')",
            "REPLACE INTO docs VALUES (9,'raisin','bread',0,'a')",
        ],
    );
    assert_eq!(doc_freq(&db, "quince"), 1);
    assert_eq!(doc_freq(&db, "mango"), 1);
    assert_eq!(doc_freq(&db, "olive"), 1);
    assert_eq!(doc_freq(&db, "cherry"), 0);
    assert_eq!(doc_freq(&db, "kiwi"), 0, "row 1 was replaced");

    // Enough deletes to force compaction.
    check_each(&mut db, "docs", &["DELETE FROM docs WHERE id < 7"]);
    assert_eq!(db.get_table("docs").unwrap().deleted_count(), 0);
    check_each(
        &mut db,
        "docs",
        &["DELETE FROM docs", "INSERT INTO docs(id,title) VALUES (1,'ume')"],
    );
    assert_eq!(doc_freq(&db, "ume"), 1);
}

#[test]
fn truncate_keeps_the_definition() {
    let mut db = setup();
    check_each(&mut db, "docs", &["TRUNCATE TABLE docs"]);
    let lookup = db.lookup_fulltext_index("search").unwrap();
    assert_eq!(lookup.index().doc_count(), 0);
    assert_eq!(lookup.index().total_doc_length(), 0);
    check_each(&mut db, "docs", &["INSERT INTO docs(id,title) VALUES (1,'ume')"]);
    assert_eq!(doc_freq(&db, "ume"), 1);
}

#[test]
fn foreign_key_actions() {
    let mut db = Database::new();
    db.set_foreign_keys_enabled(true);
    ok(&mut db, "CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT UNIQUE)");
    ok(
        &mut db,
        "CREATE TABLE docs (id INTEGER PRIMARY KEY, title TEXT REFERENCES p(name) \
         ON UPDATE CASCADE ON DELETE SET NULL, body TEXT, \
         pid INTEGER REFERENCES p(id) ON DELETE CASCADE)",
    );
    ok(&mut db, "INSERT INTO p VALUES (1,'apple'), (2,'banana'), (3,'cherry')");
    ok(
        &mut db,
        "INSERT INTO docs VALUES (1,'apple','one',2), (2,'banana','two',3), \
         (3,'cherry','three',NULL)",
    );
    db.create_fulltext_index("search", "docs", &["title", "body"]).unwrap();

    check_each(&mut db, "docs", &["UPDATE p SET name = 'quince' WHERE id = 1"]);
    assert_eq!(doc_freq(&db, "quince"), 1);
    // SET NULL on row 3, then a cascaded delete of row 2.
    check_each(&mut db, "docs", &["DELETE FROM p WHERE id = 3"]);
    assert_eq!(doc_freq(&db, "cherry"), 0);
    assert_eq!(doc_freq(&db, "two"), 0);
}

#[test]
fn sql_transactions_and_savepoints() {
    let mut db = setup();
    check_each(
        &mut db,
        "docs",
        &[
            "BEGIN",
            "UPDATE docs SET title = 'kiwi' WHERE id = 1",
            "SAVEPOINT s",
            "DELETE FROM docs WHERE id = 2",
            "INSERT INTO docs(id,title) VALUES (10,'lime')",
            "ROLLBACK TO s",
            "RELEASE s",
            "ROLLBACK",
        ],
    );
    assert_eq!(doc_freq(&db, "apple"), 1);
    assert_eq!(doc_freq(&db, "banana"), 1);
    assert_eq!(doc_freq(&db, "kiwi"), 0);

    check_each(&mut db, "docs", &["BEGIN", "DELETE FROM docs WHERE id = 2", "COMMIT"]);
    assert_eq!(doc_freq(&db, "banana"), 0);
}

#[test]
fn failed_statement_leaves_postings_matching_survivors() {
    let mut db = setup();
    assert_current(&db, "docs");
    for sql in [
        "INSERT INTO docs VALUES (20,'kiwi','',0,'k'), (1,'lime','',0,'l')",
        "UPDATE docs SET slug = 'z', title = 'mango'",
        "INSERT OR FAIL INTO docs VALUES (21,'nut','',0,'n'), (1,'oat','',0,'o')",
    ] {
        assert!(run(&mut db, sql).is_err(), "{sql} should fail");
        assert_current(&db, "docs");
    }
    assert_eq!(doc_freq(&db, "nut"), 1, "OR FAIL keeps earlier rows");
}

#[test]
fn table_and_column_renames_keep_the_index() {
    let mut db = setup();
    ok(&mut db, "DELETE FROM docs WHERE id = 3");
    ok(&mut db, "ALTER TABLE docs RENAME TO articles");
    assert_eq!(db.get_fulltext_index_metadata("search").unwrap().table_name, "articles");
    assert_current(&db, "articles");

    ok(&mut db, "ALTER TABLE articles RENAME COLUMN body TO content");
    assert_eq!(db.get_fulltext_index_metadata("search").unwrap().columns, ["title", "content"]);
    check_each(&mut db, "articles", &["INSERT INTO articles(id,content) VALUES (30,'plum')"]);

    ok(&mut db, "DROP TABLE articles");
    assert!(db.get_fulltext_index_metadata("search").is_none());
}

#[test]
fn sql_index_ddl_does_not_collide_or_create_fulltext() {
    let mut db = setup();

    let error = run(&mut db, "CREATE FULLTEXT INDEX ft ON docs (title)").unwrap_err();
    assert!(error.contains("FULLTEXT indexes are not yet implemented"), "{error}");
    assert!(db.get_fulltext_index_metadata("ft").is_none());

    // The name is taken, and the failed statement leaves no catalog entry.
    assert!(run(&mut db, "CREATE INDEX search ON docs (views)").is_err());
    assert!(!db.index_exists("search"));
    assert!(!db.catalog.index_name_exists_in_schema("main", "search"));
    ok(&mut db, "CREATE INDEX IF NOT EXISTS search ON docs (views)");
    assert!(!db.index_exists("search"));

    // And the other way round.
    ok(&mut db, "CREATE INDEX by_views ON docs (views)");
    assert!(db.create_fulltext_index("by_views", "docs", &["title"]).is_err());
}
