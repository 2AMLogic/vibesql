// ============================================================================
// Full-text index registration and maintenance (#6797)
// ============================================================================
//
// Every check compares the maintained body against an independent oracle: a
// fresh `FulltextIndex` over the table's live rows, keyed by physical position.

use std::{collections::HashSet, sync::Arc};

use vibesql_ast::{IndexColumn, OrderDirection, TableIdentifier};
use vibesql_catalog::{ColumnSchema, TableSchema};
use vibesql_types::{DataType, SqlValue};

use crate::{
    database::{indexes::fulltext::FulltextIndex, Database},
    row::Row,
    StorageError,
};

const COLUMNS: [&str; 2] = ["title", "body"];

fn text(value: &str) -> SqlValue {
    SqlValue::Varchar(arcstr::ArcStr::from(value))
}

fn doc(id: i64, title: &str, body: &str) -> Row {
    Row::from_vec(vec![SqlValue::Integer(id), text(title), text(body), SqlValue::Integer(0)])
}

fn docs_schema() -> TableSchema {
    let varchar = DataType::Varchar { max_length: None };
    TableSchema::with_primary_key(
        "docs".to_string(),
        vec![
            ColumnSchema::new("id".to_string(), DataType::Integer, false),
            ColumnSchema::new("title".to_string(), varchar.clone(), true),
            ColumnSchema::new("body".to_string(), varchar, true),
            ColumnSchema::new("views".to_string(), DataType::Integer, true),
        ],
        vec!["id".to_string()],
    )
}

/// `docs` with repeated terms, NULL / empty / stopword-only rows.
fn fixture() -> Database {
    let mut db = Database::new();
    db.create_table(docs_schema()).unwrap();
    db.insert_row("docs", doc(1, "apple banana", "apple pie with apple")).unwrap();
    db.insert_row(
        "docs",
        Row::from_vec(vec![SqlValue::Integer(2), SqlValue::Null, SqlValue::Null, SqlValue::Null]),
    )
    .unwrap();
    db.insert_row("docs", doc(3, "", "the and for")).unwrap();
    db.insert_row("docs", doc(4, "cherry", "banana smoothie")).unwrap();
    db.insert_row("docs", doc(5, "doomed", "walnut")).unwrap();
    db
}

fn create_search(db: &mut Database) {
    db.create_fulltext_index("search", "docs", &COLUMNS).unwrap();
}

fn assert_current_for(db: &Database, index: &str, table: &str) {
    let lookup = db.lookup_fulltext_index(index).unwrap();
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
    assert_eq!(lookup.index().doc_count(), table.row_count());
    lookup.index().validate().unwrap();
    for id in lookup.index().doc_ids() {
        assert_eq!(lookup.row(id).unwrap(), table.get_row(id as usize).unwrap());
    }
}

fn assert_current(db: &Database) {
    assert_current_for(db, "search", "docs");
}

/// Ids (primary keys) of the rows holding `term`.
fn ids_with(db: &Database, term: &str) -> Vec<i64> {
    let lookup = db.lookup_fulltext_index("search").unwrap();
    let mut ids: Vec<i64> = lookup
        .index()
        .postings(term)
        .iter()
        .map(|p| match lookup.row(p.doc_id).unwrap().values[0] {
            SqlValue::Integer(id) => id,
            ref other => panic!("unexpected id {other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

fn body(db: &Database) -> Arc<FulltextIndex> {
    Arc::clone(db.lookup_fulltext_index("search").unwrap().index())
}

fn position_of(db: &Database, id: i64) -> usize {
    db.get_table("docs")
        .unwrap()
        .scan_live()
        .find(|(_, row)| row.values[0] == SqlValue::Integer(id))
        .unwrap()
        .0
}

#[test]
fn backfill_covers_live_rows_of_a_table_with_tombstones() {
    let mut db = fixture();
    assert!(db.delete_by_pk_fast("docs", &[SqlValue::Integer(5)]).unwrap());
    assert_eq!(db.get_table("docs").unwrap().deleted_count(), 1, "slot not compacted");

    create_search(&mut db);
    assert_current(&db);

    let lookup = db.lookup_fulltext_index("search").unwrap();
    let index = lookup.index();
    // NULL, empty and stopword-only rows are zero-length documents.
    assert_eq!(index.doc_count(), 4);
    assert_eq!(index.doc_length(position_of(&db, 2) as u64), Some(0));
    assert_eq!(index.doc_length(position_of(&db, 3) as u64), Some(0));
    // Repeats across both fields add up.
    assert_eq!(index.term_freq("apple", position_of(&db, 1) as u64), 3);
    assert_eq!(index.doc_freq("banana"), 2);
    assert_eq!(index.doc_freq("walnut"), 0);
    assert_eq!(lookup.metadata().columns, COLUMNS);
    assert_eq!(lookup.metadata().schema, "main");
    assert_eq!(lookup.metadata().table_name, "docs");
}

#[test]
fn unchanged_data_reuses_the_body() {
    let mut db = fixture();
    create_search(&mut db);
    let first = body(&db);
    assert!(Arc::ptr_eq(&first, &body(&db)));

    db.rebuild_fulltext_index("search").unwrap();
    let rebuilt = body(&db);
    assert!(!Arc::ptr_eq(&first, &rebuilt));
    assert_eq!(*first, *rebuilt);

    db.insert_row("docs", doc(6, "fig", "fig jam")).unwrap();
    assert!(!Arc::ptr_eq(&rebuilt, &body(&db)));
    assert!(Arc::ptr_eq(&body(&db), &body(&db)));
}

#[test]
fn database_mutations_keep_postings_current() {
    let mut db = fixture();
    create_search(&mut db);

    // Insert after a tombstone, before compaction.
    db.delete_by_pk_fast("docs", &[SqlValue::Integer(4)]).unwrap();
    assert_current(&db);
    db.insert_row("docs", doc(6, "fig", "banana")).unwrap();
    assert_current(&db);
    assert_eq!(ids_with(&db, "banana"), [1, 6]);

    db.insert_rows_batch("docs", vec![doc(7, "grape", "juice"), doc(8, "kiwi", "kiwi")]).unwrap();
    assert_current(&db);
    db.insert_rows_iter("docs", vec![doc(9, "lemon", ""), doc(10, "mango", "")].into_iter(), 1)
        .unwrap();
    assert_current(&db);
    assert_eq!(ids_with(&db, "mango"), [10]);

    // Indexed column, then an unrelated one.
    db.update_row_by_pk("docs", SqlValue::Integer(7), vec![("body", text("vinegar"))]).unwrap();
    assert_current(&db);
    assert_eq!(ids_with(&db, "vinegar"), [7]);
    assert!(ids_with(&db, "juice").is_empty());
    db.update_row_by_pk("docs", SqlValue::Integer(7), vec![("views", SqlValue::Integer(9))])
        .unwrap();
    assert_current(&db);

    assert!(db
        .update_row_matching(
            "docs",
            |r| r.values[0] == SqlValue::Integer(8),
            vec![("title", text("nectarine"))],
        )
        .unwrap());
    assert_current(&db);
    assert!(db.delete_row_matching("docs", |r| r.values[0] == SqlValue::Integer(9)).unwrap());
    assert_current(&db);
    assert!(ids_with(&db, "lemon").is_empty());
}

#[test]
fn direct_table_mutations_keep_postings_current() {
    let mut db = fixture();
    create_search(&mut db);
    let changed: HashSet<usize> = [1].into_iter().collect();

    db.get_table_mut("docs").unwrap().insert(doc(6, "fig", "")).unwrap();
    assert_current(&db);
    db.get_table_mut("docs").unwrap().insert_batch(vec![doc(7, "grape", "")]).unwrap();
    assert_current(&db);
    db.get_table_mut("docs").unwrap().update_row(0, doc(1, "olive", "")).unwrap();
    assert_current(&db);
    db.get_table_mut("docs")
        .unwrap()
        .update_row_selective(0, doc(1, "papaya", ""), &changed)
        .unwrap();
    assert_current(&db);
    let old = db.get_table("docs").unwrap().get_row(0).unwrap().clone();
    db.get_table_mut("docs").unwrap().update_row_unchecked(0, doc(1, "quince", ""), &old, &changed);
    assert_current(&db);
    db.get_table_mut("docs").unwrap().update_column_inplace(0, 1, text("raisin"));
    assert_current(&db);
    assert_eq!(ids_with(&db, "raisin"), [1]);
    db.get_table_mut("docs").unwrap().rows_mut()[0].values[1] = text("satsuma");
    assert_current(&db);

    assert!(db.get_table_mut("docs").unwrap().mark_deleted_inplace(0));
    assert_current(&db);
    db.get_table_mut("docs").unwrap().delete_by_indices(&[1]);
    assert_current(&db);
}

#[test]
fn compaction_renumbers_documents() {
    for batch in [false, true] {
        let mut db = fixture();
        create_search(&mut db);
        let before = position_of(&db, 4) as u64;
        assert!(db.lookup_fulltext_index("search").unwrap().index().contains(before));

        let table = db.get_table_mut("docs").unwrap();
        let result = if batch {
            table.delete_by_indices_batch(&[0, 1, 2])
        } else {
            table.delete_by_indices(&[0, 1, 2])
        };
        assert!(result.compacted);
        db.rebuild_indexes("docs");
        assert_current(&db);
        assert_eq!(position_of(&db, 4), 0);
        assert_eq!(ids_with(&db, "cherry"), [4]);

        db.insert_row("docs", doc(6, "fig", "")).unwrap();
        assert_current(&db);
    }

    // The interleaved per-row DELETE path compacts as a separate step.
    let mut db = fixture();
    create_search(&mut db);
    let table = db.get_table_mut("docs").unwrap();
    for position in 0..3 {
        table.mark_deleted_inplace(position);
    }
    assert_current(&db);
    assert!(db.get_table_mut("docs").unwrap().compact_if_needed());
    assert_current(&db);
}

#[test]
fn failed_writes_leave_postings_matching_surviving_rows() {
    let mut db = fixture();
    create_search(&mut db);

    // `id` is NOT NULL.
    let bad = Row::from_vec(vec![SqlValue::Null, text("orphan"), SqlValue::Null, SqlValue::Null]);
    assert!(db.insert_row("docs", bad.clone()).is_err());
    assert_current(&db);
    assert!(db.get_table_mut("docs").unwrap().update_row(0, bad.clone()).is_err());
    assert_current(&db);
    assert!(db.insert_rows_batch("docs", vec![doc(6, "fig", ""), bad.clone()]).is_err());
    assert_current(&db);
    assert!(ids_with(&db, "fig").is_empty());

    // The streaming API commits batch by batch: the first one survives.
    assert!(db.insert_rows_iter("docs", vec![doc(7, "grape", ""), bad].into_iter(), 1).is_err());
    assert_current(&db);
    assert_eq!(ids_with(&db, "grape"), [7]);
}

#[test]
fn truncate_empties_the_corpus_and_keeps_the_definition() {
    let mut db = fixture();
    create_search(&mut db);
    db.get_table_mut("docs").unwrap().clear();
    db.rebuild_indexes("docs");

    let index = body(&db);
    assert_eq!(index.doc_count(), 0);
    assert_eq!(index.term_count(), 0);
    assert_eq!(index.total_doc_length(), 0);

    db.insert_row("docs", doc(1, "fig", "jam")).unwrap();
    assert_current(&db);
    assert_eq!(ids_with(&db, "fig"), [1]);
}

fn mutate_everything(db: &mut Database) {
    db.insert_row("docs", doc(6, "fig", "jam")).unwrap();
    db.update_row_by_pk("docs", SqlValue::Integer(1), vec![("title", text("olive"))]).unwrap();
    db.delete_by_pk_fast("docs", &[SqlValue::Integer(4)]).unwrap();
}

#[test]
fn rollback_restores_postings_and_definitions() {
    let mut db = fixture();
    create_search(&mut db);
    let committed = body(&db);

    // Read inside the transaction, so a body of uncommitted rows exists.
    db.begin_transaction().unwrap();
    mutate_everything(&mut db);
    assert_current(&db);
    db.rollback_transaction().unwrap();
    assert_current(&db);
    assert_eq!(*body(&db), *committed);

    // Same without any read inside the transaction.
    db.begin_transaction().unwrap();
    mutate_everything(&mut db);
    db.rollback_transaction().unwrap();
    assert_current(&db);
    assert_eq!(*body(&db), *committed);

    // Create and drop are both undone.
    db.begin_transaction().unwrap();
    db.create_fulltext_index("other", "docs", &["title"]).unwrap();
    db.drop_fulltext_index("search").unwrap();
    db.rollback_transaction().unwrap();
    assert!(db.get_fulltext_index_metadata("other").is_none());
    assert_current(&db);

    // DROP TABLE too.
    db.begin_transaction().unwrap();
    db.drop_table("docs").unwrap();
    assert!(db.get_fulltext_index_metadata("search").is_none());
    db.rollback_transaction().unwrap();
    assert_current(&db);

    db.begin_transaction().unwrap();
    mutate_everything(&mut db);
    db.commit_transaction().unwrap();
    assert_current(&db);
    assert_eq!(ids_with(&db, "olive"), [1]);
}

#[test]
fn savepoint_rollback_restores_postings_and_definitions() {
    let mut db = fixture();
    create_search(&mut db);
    db.begin_transaction().unwrap();
    db.insert_row("docs", doc(10, "mango", "")).unwrap();
    db.create_savepoint("sp".to_string()).unwrap();
    let at_savepoint = body(&db);

    mutate_everything(&mut db);
    db.create_fulltext_index("other", "docs", &["title"]).unwrap();
    assert_current(&db);
    db.rollback_to_savepoint("sp".to_string()).unwrap();
    assert!(db.get_fulltext_index_metadata("other").is_none());
    assert_current(&db);
    assert_eq!(*body(&db), *at_savepoint);

    // Statement savepoint.
    assert!(db.arm_statement_savepoint());
    mutate_everything(&mut db);
    db.drop_fulltext_index("search").unwrap();
    assert!(db.rollback_statement_savepoint());
    assert_current(&db);
    assert_eq!(*body(&db), *at_savepoint);

    db.commit_transaction().unwrap();
    assert_current(&db);
    assert_eq!(ids_with(&db, "mango"), [10]);
}

fn add_other_schema(db: &mut Database) {
    db.catalog.create_schema("other".to_string()).unwrap();
    db.create_table_with_identifier(
        docs_schema(),
        TableIdentifier::qualified("other", false, "docs", false),
    )
    .unwrap();
    db.insert_row("other.docs", doc(1, "zebra", "zebra crossing")).unwrap();
}

#[test]
fn same_name_is_independent_across_schemas() {
    let mut db = fixture();
    add_other_schema(&mut db);
    create_search(&mut db);
    db.create_fulltext_index("search", "other.docs", &COLUMNS).unwrap();

    assert_current_for(&db, "main.search", "main.docs");
    assert_current_for(&db, "other.search", "other.docs");
    assert_eq!(body(&db).doc_freq("zebra"), 0, "bare name resolves to main");

    db.insert_row("other.docs", doc(2, "yak", "")).unwrap();
    assert_current_for(&db, "other.search", "other.docs");
    assert_current_for(&db, "main.search", "main.docs");

    db.drop_fulltext_index("other.search").unwrap();
    assert!(db.get_fulltext_index_metadata("other.search").is_none());
    assert_current_for(&db, "main.search", "main.docs");

    // Dropping a table drops only its own schema's index.
    db.create_fulltext_index("search", "other.docs", &COLUMNS).unwrap();
    db.drop_table("main.docs").unwrap();
    assert!(db.get_fulltext_index_metadata("main.search").is_none());
    assert!(matches!(db.lookup_fulltext_index("main.search"), Err(StorageError::IndexNotFound(_))));
    assert_current_for(&db, "other.search", "other.docs");
}

fn index_column(name: &str) -> IndexColumn {
    IndexColumn::new_column(name.to_string(), OrderDirection::Asc)
}

#[test]
fn invalid_definitions_change_nothing() {
    let mut db = fixture();
    create_search(&mut db);
    db.create_index("btree".to_string(), "docs".to_string(), false, vec![index_column("views")])
        .unwrap();
    let before = body(&db);
    let metadata = db.get_fulltext_index_metadata("search").unwrap().clone();

    let none: [&str; 0] = [];
    assert!(matches!(
        db.create_fulltext_index("a", "nope", &COLUMNS),
        Err(StorageError::TableNotFound(_))
    ));
    assert!(matches!(
        db.create_fulltext_index("a", "docs", &["title", "nope"]),
        Err(StorageError::ColumnNotFound { .. })
    ));
    for columns in [&none[..], &["views"], &["title", "TITLE"]] {
        assert!(matches!(
            db.create_fulltext_index("a", "docs", columns),
            Err(StorageError::InvalidIndexColumn(_))
        ));
    }
    for name in ["", "main.a"] {
        assert!(db.create_fulltext_index(name, "docs", &COLUMNS).is_err());
    }
    for name in ["search", "SEARCH", "btree", "docs"] {
        assert!(matches!(
            db.create_fulltext_index(name, "docs", &["title"]),
            Err(StorageError::IndexAlreadyExists(_))
        ));
    }
    db.get_table_mut("docs").unwrap().schema_mut().columns[2].generated_expr =
        Some(vibesql_ast::Expression::Literal(SqlValue::Null));
    assert!(matches!(
        db.create_fulltext_index("a", "docs", &["body"]),
        Err(StorageError::InvalidIndexColumn(_))
    ));
    db.get_table_mut("docs").unwrap().schema_mut().columns[2].generated_expr = None;

    assert!(db.get_fulltext_index_metadata("a").is_none());
    assert_eq!(db.list_fulltext_indexes_for_table("docs"), [&metadata]);
    assert_eq!(*body(&db), *before);
    assert!(matches!(db.drop_fulltext_index("a"), Err(StorageError::IndexNotFound(_))));
}

#[test]
fn fulltext_is_never_an_ordered_key_index() {
    let mut db = fixture();
    create_search(&mut db);

    assert!(!db.index_exists("search"));
    assert!(db.get_index("search").is_none());
    assert!(db.get_index_data("search").is_none());
    assert!(db.lookup_by_index("search", &[text("apple")]).is_err());
    assert!(db.list_indexes().is_empty());
    assert!(db.drop_index("search").is_err());
    db.rebuild_indexes("docs");
    assert!(!db.index_exists("search"));

    assert!(matches!(
        db.create_index(
            "Search".to_string(),
            "docs".to_string(),
            false,
            vec![index_column("views")]
        ),
        Err(StorageError::IndexAlreadyExists(_))
    ));
    assert!(!db.index_exists("search"));
    assert_current(&db);
}

#[test]
fn schema_changes_never_yield_a_stale_body() {
    let mut db = fixture();
    create_search(&mut db);

    db.get_table_mut("docs").unwrap().schema_mut().rename_column(2, "content").unwrap();
    db.rename_column_in_table_indexes("docs", "body", "content");
    assert_eq!(db.get_fulltext_index_metadata("search").unwrap().columns, ["title", "content"]);
    assert_current(&db);

    db.get_table_mut("docs").unwrap().schema_mut().columns[2].data_type = DataType::Integer;
    assert!(matches!(db.lookup_fulltext_index("search"), Err(StorageError::InvalidIndexColumn(_))));
}

#[test]
fn clone_and_reset_are_isolated() {
    let mut db = fixture();
    create_search(&mut db);
    let mut copy = db.clone();
    assert_current(&copy);

    copy.insert_row("docs", doc(6, "fig", "")).unwrap();
    db.insert_row("docs", doc(6, "yam", "")).unwrap();
    assert_eq!(ids_with(&copy, "fig"), [6]);
    assert_eq!(ids_with(&db, "yam"), [6]);
    assert!(ids_with(&db, "fig").is_empty());

    db.reset();
    assert!(db.get_fulltext_index_metadata("search").is_none());
}

#[test]
fn mvcc_vacuum_keeps_postings_current() {
    let mut db = fixture();
    create_search(&mut db);
    for position in 0..3 {
        db.get_table_mut("docs").unwrap().stamp_row_xmax_inplace(position, 1);
    }
    db.set_next_txn_id(10).unwrap();
    assert_current(&db);

    let reclaimed = db.vacuum_mvcc().unwrap();
    assert_eq!(reclaimed, if crate::mvcc::mvcc_enabled() { 3 } else { 0 });
    assert_current(&db);
}

#[test]
fn vector_and_fulltext_registration_use_the_same_owner() {
    use vibesql_ast::VectorDistanceMetric::L2;

    for hnsw in [false, true] {
        let mut db = Database::new();
        db.catalog.create_schema("aux".into()).unwrap();
        for owner in ["main", "aux"] {
            let schema = TableSchema::new(
                "notes".into(),
                vec![
                    ColumnSchema::new("title".into(), DataType::Varchar { max_length: None }, true),
                    ColumnSchema::new("embedding".into(), DataType::Vector { dimensions: 2 }, true),
                ],
            );
            db.create_table_with_identifier(
                schema,
                TableIdentifier::qualified(owner, false, "notes", false),
            )
            .unwrap();
            db.insert_row(
                &format!("{owner}.notes"),
                Row::new(vec![text(owner), SqlValue::Vector(vec![1.0, 2.0])]),
            )
            .unwrap();
        }
        let vector = |db: &mut Database, name: &str, table: &str| {
            if hnsw {
                db.create_hnsw_index(
                    name.into(),
                    "notes".into(),
                    table,
                    "embedding".into(),
                    1,
                    2,
                    4,
                    8,
                    L2,
                )
            } else {
                db.create_ivfflat_index(
                    name.into(),
                    "notes".into(),
                    table,
                    "embedding".into(),
                    1,
                    2,
                    1,
                    L2,
                )
            }
        };

        vector(&mut db, "first", "aux.notes").unwrap();
        assert!(matches!(
            db.create_fulltext_index("FIRST", "aux.notes", &["title"]),
            Err(StorageError::IndexAlreadyExists(_))
        ));
        db.create_fulltext_index("first", "main.notes", &["title"]).unwrap();

        db.create_fulltext_index("second", "aux.notes", &["title"]).unwrap();
        assert!(matches!(
            vector(&mut db, "SECOND", "aux.notes"),
            Err(StorageError::IndexAlreadyExists(_))
        ));
        vector(&mut db, "second", "main.notes").unwrap();
        assert_eq!(db.get_index("aux.first").unwrap().schema, "aux");
        assert!(db.get_index("main.first").is_none());
        assert_eq!(db.get_index("main.second").unwrap().schema, "main");
        assert!(db.get_index("aux.second").is_none());
        for name in ["aux.first", "main.second"] {
            let hits = if hnsw {
                db.set_hnsw_ef_search(name, 8).unwrap();
                db.search_hnsw_index(name, &[1.0, 2.0], 1).unwrap()
            } else {
                db.set_ivfflat_probes(name, 1).unwrap();
                db.search_ivfflat_index(name, &[1.0, 2.0], 1).unwrap()
            };
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].0, 0);
        }
        db.drop_table("aux.notes").unwrap();
        assert!(db.get_index("main.second").is_some());
        assert!(db.get_index("aux.first").is_none());
        assert!(db.lookup_fulltext_index("aux.second").is_err());
        assert_eq!(db.lookup_fulltext_index("main.first").unwrap().index().doc_freq("main"), 1);
    }
}

#[test]
fn restore_checks_the_whole_batch_and_can_be_retried() {
    let mut db = fixture();
    add_other_schema(&mut db);
    let mut other = docs_schema();
    other.name = "articles".into();
    db.create_table(other).unwrap();
    db.create_fulltext_index("a_first", "docs", &["title"]).unwrap();
    create_search(&mut db);
    let detached = db.take_fulltext_indexes_for_table("docs");

    // "search" sorts last. Its new owner must survive, and the earlier
    // definition must not be installed when the batch fails.
    db.create_fulltext_index("Search", "articles", &["body"]).unwrap();
    assert!(matches!(
        db.restore_fulltext_indexes(&detached, "docs"),
        Err(StorageError::IndexAlreadyExists(_))
    ));
    assert!(!db.fulltext_index_exists_in_schema("main", "a_first"));
    let preserved = db.lookup_fulltext_index("main.search").unwrap();
    assert_eq!(preserved.metadata().table_name, "articles");
    assert_eq!(preserved.metadata().columns, ["body"]);

    assert!(db.restore_fulltext_indexes(&detached, "other.docs").is_err());
    assert!(!db.fulltext_index_exists_in_schema("other", "a_first"));

    db.drop_fulltext_index("main.search").unwrap();
    db.restore_fulltext_indexes(&detached, "main.docs").unwrap();
    assert_current(&db);
    assert_eq!(db.list_fulltext_indexes_for_table("docs").len(), 2);
}

#[test]
fn orphaned_physical_rows_cannot_supply_a_fulltext_lookup() {
    let mut db = fixture();
    create_search(&mut db);
    db.catalog.drop_table("docs").unwrap();
    assert!(db.lookup_fulltext_index("search").is_err());
    assert!(db.create_fulltext_index("new", "docs", &COLUMNS).is_err());
    db.create_table(docs_schema()).unwrap();
    assert!(db.list_fulltext_indexes_for_table("docs").is_empty());
    assert!(db.lookup_fulltext_index("search").is_err());
}
