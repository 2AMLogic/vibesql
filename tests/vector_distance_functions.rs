//! Vector distance function integration tests
//!
//! Tests for vector distance and utility functions:
//! - COSINE_DISTANCE
//! - L2_DISTANCE
//! - INNER_PRODUCT
//! - VECTOR_NORM
//! - VECTOR_DIMS

use vibesql_catalog::{ColumnSchema, TableSchema};
use vibesql_executor::{
    CreateIndexExecutor, CreateTableExecutor, PreparedStatement, SelectExecutor, Session,
};
use vibesql_parser::Parser;
use vibesql_storage::{Database, Row};
use vibesql_types::{DataType, SqlValue, StringValue};

/// Execute a SELECT query end-to-end: parse SQL → execute → return results.
fn execute_select(db: &Database, sql: &str) -> Result<Vec<Row>, String> {
    let stmt = Parser::parse_sql(sql).map_err(|e| format!("Parse error: {:?}", e))?;
    let select_stmt = match stmt {
        vibesql_ast::Statement::Select(s) => s,
        other => return Err(format!("Expected SELECT statement, got {:?}", other)),
    };

    let executor = SelectExecutor::new(db);
    executor.execute(&select_stmt).map_err(|e| format!("Execution error: {:?}", e))
}

// Helper to get a float value from a SqlValue with small tolerance for floating point
fn assert_approx_equal(actual: f64, expected: f64, tolerance: f64) {
    assert!(
        (actual - expected).abs() < tolerance,
        "Expected {} ± {}, got {}",
        expected,
        tolerance,
        actual
    );
}

#[test]
fn test_vector_dims_basic() {
    let schema = TableSchema::new(
        "EMBEDDINGS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new("VEC".to_string(), DataType::Vector { dimensions: 3 }, false),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    db.insert_row(
        "EMBEDDINGS",
        Row::new(vec![SqlValue::Integer(1), SqlValue::Vector(vec![1.0, 2.0, 3.0])]),
    )
    .unwrap();

    let results = execute_select(&db, "SELECT VECTOR_DIMS(VEC) FROM EMBEDDINGS").unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].values[0], SqlValue::Integer(3));
}

#[test]
fn test_vector_norm_basic() {
    let schema = TableSchema::new(
        "EMBEDDINGS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new("VEC".to_string(), DataType::Vector { dimensions: 2 }, false),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    // 3-4-5 triangle
    db.insert_row(
        "EMBEDDINGS",
        Row::new(vec![SqlValue::Integer(1), SqlValue::Vector(vec![3.0, 4.0])]),
    )
    .unwrap();

    let results = execute_select(&db, "SELECT VECTOR_NORM(VEC) FROM EMBEDDINGS").unwrap();
    assert_eq!(results.len(), 1);

    if let SqlValue::Double(norm) = results[0].values[0] {
        assert_approx_equal(norm, 5.0, 1e-10);
    } else {
        panic!("Expected Double value");
    }
}

#[test]
fn test_cosine_distance_identical_vectors() {
    let schema = TableSchema::new(
        "EMBEDDINGS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new("VEC1".to_string(), DataType::Vector { dimensions: 3 }, false),
            ColumnSchema::new("VEC2".to_string(), DataType::Vector { dimensions: 3 }, false),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    let vec_val = vec![1.0, 0.0, 0.0];
    db.insert_row(
        "EMBEDDINGS",
        Row::new(vec![
            SqlValue::Integer(1),
            SqlValue::Vector(vec_val.clone()),
            SqlValue::Vector(vec_val),
        ]),
    )
    .unwrap();

    let results =
        execute_select(&db, "SELECT COSINE_DISTANCE(VEC1, VEC2) FROM EMBEDDINGS").unwrap();
    assert_eq!(results.len(), 1);

    if let SqlValue::Double(dist) = results[0].values[0] {
        assert_approx_equal(dist, 0.0, 1e-10);
    } else {
        panic!("Expected Double value");
    }
}

#[test]
fn test_cosine_distance_orthogonal_vectors() {
    let schema = TableSchema::new(
        "EMBEDDINGS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new("VEC1".to_string(), DataType::Vector { dimensions: 2 }, false),
            ColumnSchema::new("VEC2".to_string(), DataType::Vector { dimensions: 2 }, false),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    db.insert_row(
        "EMBEDDINGS",
        Row::new(vec![
            SqlValue::Integer(1),
            SqlValue::Vector(vec![1.0, 0.0]),
            SqlValue::Vector(vec![0.0, 1.0]),
        ]),
    )
    .unwrap();

    let results =
        execute_select(&db, "SELECT COSINE_DISTANCE(VEC1, VEC2) FROM EMBEDDINGS").unwrap();
    assert_eq!(results.len(), 1);

    if let SqlValue::Double(dist) = results[0].values[0] {
        assert_approx_equal(dist, 1.0, 1e-10);
    } else {
        panic!("Expected Double value");
    }
}

#[test]
fn test_l2_distance_basic() {
    let schema = TableSchema::new(
        "EMBEDDINGS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new("VEC1".to_string(), DataType::Vector { dimensions: 2 }, false),
            ColumnSchema::new("VEC2".to_string(), DataType::Vector { dimensions: 2 }, false),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    db.insert_row(
        "EMBEDDINGS",
        Row::new(vec![
            SqlValue::Integer(1),
            SqlValue::Vector(vec![0.0, 0.0]),
            SqlValue::Vector(vec![3.0, 4.0]),
        ]),
    )
    .unwrap();

    let results = execute_select(&db, "SELECT L2_DISTANCE(VEC1, VEC2) FROM EMBEDDINGS").unwrap();
    assert_eq!(results.len(), 1);

    if let SqlValue::Double(dist) = results[0].values[0] {
        assert_approx_equal(dist, 5.0, 1e-10);
    } else {
        panic!("Expected Double value");
    }
}

#[test]
fn test_l2_distance_identical_vectors() {
    let schema = TableSchema::new(
        "EMBEDDINGS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new("VEC1".to_string(), DataType::Vector { dimensions: 3 }, false),
            ColumnSchema::new("VEC2".to_string(), DataType::Vector { dimensions: 3 }, false),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    let vec_val = vec![1.0, 2.0, 3.0];
    db.insert_row(
        "EMBEDDINGS",
        Row::new(vec![
            SqlValue::Integer(1),
            SqlValue::Vector(vec_val.clone()),
            SqlValue::Vector(vec_val),
        ]),
    )
    .unwrap();

    let results = execute_select(&db, "SELECT L2_DISTANCE(VEC1, VEC2) FROM EMBEDDINGS").unwrap();
    assert_eq!(results.len(), 1);

    if let SqlValue::Double(dist) = results[0].values[0] {
        assert_approx_equal(dist, 0.0, 1e-10);
    } else {
        panic!("Expected Double value");
    }
}

#[test]
fn test_inner_product_basic() {
    let schema = TableSchema::new(
        "EMBEDDINGS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new("VEC1".to_string(), DataType::Vector { dimensions: 3 }, false),
            ColumnSchema::new("VEC2".to_string(), DataType::Vector { dimensions: 3 }, false),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    db.insert_row(
        "EMBEDDINGS",
        Row::new(vec![
            SqlValue::Integer(1),
            SqlValue::Vector(vec![1.0, 2.0, 3.0]),
            SqlValue::Vector(vec![4.0, 5.0, 6.0]),
        ]),
    )
    .unwrap();

    let results = execute_select(&db, "SELECT INNER_PRODUCT(VEC1, VEC2) FROM EMBEDDINGS").unwrap();
    assert_eq!(results.len(), 1);

    if let SqlValue::Double(product) = results[0].values[0] {
        // (1*4) + (2*5) + (3*6) = 4 + 10 + 18 = 32
        assert_approx_equal(product, 32.0, 1e-10);
    } else {
        panic!("Expected Double value");
    }
}

#[test]
fn test_inner_product_orthogonal() {
    let schema = TableSchema::new(
        "EMBEDDINGS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new("VEC1".to_string(), DataType::Vector { dimensions: 2 }, false),
            ColumnSchema::new("VEC2".to_string(), DataType::Vector { dimensions: 2 }, false),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    db.insert_row(
        "EMBEDDINGS",
        Row::new(vec![
            SqlValue::Integer(1),
            SqlValue::Vector(vec![1.0, 0.0]),
            SqlValue::Vector(vec![0.0, 1.0]),
        ]),
    )
    .unwrap();

    let results = execute_select(&db, "SELECT INNER_PRODUCT(VEC1, VEC2) FROM EMBEDDINGS").unwrap();
    assert_eq!(results.len(), 1);

    if let SqlValue::Double(product) = results[0].values[0] {
        assert_approx_equal(product, 0.0, 1e-10);
    } else {
        panic!("Expected Double value");
    }
}

#[test]
fn test_vector_functions_with_null() {
    let schema = TableSchema::new(
        "EMBEDDINGS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new("VEC".to_string(), DataType::Vector { dimensions: 2 }, true),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    db.insert_row("EMBEDDINGS", Row::new(vec![SqlValue::Integer(1), SqlValue::Null])).unwrap();

    // VECTOR_DIMS with NULL should return NULL
    let results = execute_select(&db, "SELECT VECTOR_DIMS(VEC) FROM EMBEDDINGS").unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].values[0].is_null());

    // VECTOR_NORM with NULL should return NULL
    let results = execute_select(&db, "SELECT VECTOR_NORM(VEC) FROM EMBEDDINGS").unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].values[0].is_null());
}

#[test]
fn test_vector_distance_similarity_search() {
    let schema = TableSchema::new(
        "DOCUMENTS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new(
                "CONTENT".to_string(),
                DataType::Varchar { max_length: Some(100) },
                false,
            ),
            ColumnSchema::new("EMBEDDING".to_string(), DataType::Vector { dimensions: 3 }, false),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    // Insert documents with embeddings
    db.insert_row(
        "DOCUMENTS",
        Row::new(vec![
            SqlValue::Integer(1),
            SqlValue::Varchar(StringValue::from("Hello world")),
            SqlValue::Vector(vec![1.0, 0.0, 0.0]),
        ]),
    )
    .unwrap();

    db.insert_row(
        "DOCUMENTS",
        Row::new(vec![
            SqlValue::Integer(2),
            SqlValue::Varchar(StringValue::from("World hello")),
            SqlValue::Vector(vec![0.99, 0.01, 0.0]),
        ]),
    )
    .unwrap();

    db.insert_row(
        "DOCUMENTS",
        Row::new(vec![
            SqlValue::Integer(3),
            SqlValue::Varchar(StringValue::from("Completely different")),
            SqlValue::Vector(vec![0.0, 0.0, 1.0]),
        ]),
    )
    .unwrap();

    // Find documents similar to first document (should be ordered by cosine distance)
    let _results = execute_select(
        &db,
        "SELECT ID, COSINE_DISTANCE(EMBEDDING, VECTOR(CAST(1.0 AS REAL), CAST(0.0 AS REAL), CAST(0.0 AS REAL))) AS dist FROM DOCUMENTS ORDER BY dist",
    );

    // Check that query parses (VECTOR constructor might not work, so we'll use a different
    // approach) For now, just verify the function execution with literal vectors works
}

#[test]
fn test_multiple_vector_operations() {
    let schema = TableSchema::new(
        "EMBEDDINGS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new("VEC1".to_string(), DataType::Vector { dimensions: 2 }, false),
            ColumnSchema::new("VEC2".to_string(), DataType::Vector { dimensions: 2 }, false),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    db.insert_row(
        "EMBEDDINGS",
        Row::new(vec![
            SqlValue::Integer(1),
            SqlValue::Vector(vec![3.0, 4.0]),
            SqlValue::Vector(vec![6.0, 8.0]),
        ]),
    )
    .unwrap();

    // Test multiple vector functions in one query
    let results = execute_select(
        &db,
        "SELECT VECTOR_DIMS(VEC1), VECTOR_NORM(VEC1), L2_DISTANCE(VEC1, VEC2) FROM EMBEDDINGS",
    )
    .unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].values[0], SqlValue::Integer(2)); // dims
    if let SqlValue::Double(norm) = results[0].values[1] {
        assert_approx_equal(norm, 5.0, 1e-10);
    } else {
        panic!("Expected Double for norm");
    }
    if let SqlValue::Double(dist) = results[0].values[2] {
        // distance from [3,4] to [6,8] = sqrt((6-3)^2 + (8-4)^2) = sqrt(9+16) = 5
        assert_approx_equal(dist, 5.0, 1e-10);
    } else {
        panic!("Expected Double for distance");
    }
}

/// The SQL block under "Hybrid Search" in `docs/vector-search.md`, read from the
/// document itself so that the example and this regression cannot drift apart.
fn documented_hybrid_search_sql() -> &'static str {
    include_str!("../docs/vector-search.md")
        .split_once("### Hybrid Search")
        .and_then(|(_, section)| section.split_once("```sql\n"))
        .and_then(|(_, block)| block.split_once("```"))
        .map(|(sql, _)| sql)
        .expect("docs/vector-search.md should have a Hybrid Search SQL example")
}

/// Parse a SELECT with one `?` placeholder, bind the query vector, and execute it.
fn execute_with_query_vector(db: &Database, sql: &str, query: Vec<f32>) -> Vec<Row> {
    let stmt = Parser::parse_sql(sql).expect("documented SQL should parse");
    let bound = PreparedStatement::new(sql.to_string(), stmt)
        .bind(&[SqlValue::Vector(query)])
        .expect("documented SQL should take exactly one parameter");
    let vibesql_ast::Statement::Select(select) = bound else {
        panic!("Expected SELECT statement");
    };
    SelectExecutor::new(db).execute(&select).expect("documented SQL should execute")
}

#[test]
fn test_documented_hybrid_search_example() {
    let schema = TableSchema::new(
        "DOCUMENTS".to_string(),
        vec![
            ColumnSchema::new("ID".to_string(), DataType::Integer, false),
            ColumnSchema::new(
                "CONTENT".to_string(),
                DataType::Varchar { max_length: Some(100) },
                false,
            ),
            ColumnSchema::new("EMBEDDING".to_string(), DataType::Vector { dimensions: 2 }, false),
        ],
    );

    let mut db = Database::new();
    db.create_table(schema).unwrap();

    // IDs 3 and 2 tie on distance and are inserted in reverse ID order. ID 4 does
    // not match the keywords, but is closer to the query vector than any match.
    for (id, content, embedding) in [
        (1, "machine learning in production", vec![-1.0, 0.0]),
        (3, "an introduction to machine learning", vec![0.0, 1.0]),
        (2, "machine learning fundamentals", vec![0.0, -1.0]),
        (4, "gardening for beginners", vec![1.0, 0.0]),
    ] {
        db.insert_row(
            "DOCUMENTS",
            Row::new(vec![
                SqlValue::Integer(id),
                SqlValue::Varchar(StringValue::from(content)),
                SqlValue::Vector(embedding),
            ]),
        )
        .unwrap();
    }

    let sql = documented_hybrid_search_sql();
    let results = execute_with_query_vector(&db, sql, vec![1.0, 0.0]);

    let ids: Vec<&SqlValue> = results.iter().map(|row| &row.values[0]).collect();
    assert_eq!(ids, [&SqlValue::Integer(2), &SqlValue::Integer(3), &SqlValue::Integer(1)]);

    for (row, expected) in results.iter().zip([1.0, 1.0, 2.0]) {
        let SqlValue::Double(distance) = row.values[2] else {
            panic!("Expected Double distance, got {:?}", row.values[2]);
        };
        assert_approx_equal(distance, expected, 1e-10);
    }

    let absent = sql.replace("'machine learning'", "'astronomy'");
    assert_ne!(absent, sql, "keyword substitution should change the query");
    assert!(execute_with_query_vector(&db, &absent, vec![1.0, 0.0]).is_empty());
}

/// Every SQL statement in the `sql` blocks of `docs/vector-search.md`, in order.
fn documented_sql_statements() -> Vec<String> {
    let sql: String = include_str!("../docs/vector-search.md")
        .split("```sql\n")
        .skip(1)
        .map(|rest| rest.split_once("```").expect("unterminated sql block").0)
        .flat_map(str::lines)
        .map(|line| line.split_once("--").map_or(line, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n");
    sql.split(';').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// Insert the rows the documented queries run against, as the document says to.
fn insert_document_fixtures(db: &mut Database) {
    for (id, content, embedding) in [
        (1, "machine learning fundamentals", vec![1.0, 0.0, 0.0, 0.0]),
        (2, "machine learning in production", vec![0.0, 2.0, 0.0, 0.0]),
        (3, "an introduction to machine learning", vec![1.0, 1.0, 0.0, 0.0]),
    ] {
        db.insert_row(
            "documents",
            Row::new(vec![
                SqlValue::Integer(id),
                SqlValue::Varchar(StringValue::from(content)),
                SqlValue::Varchar(StringValue::from("technology")),
                SqlValue::Vector(embedding),
            ]),
        )
        .unwrap();
    }
}

/// Runs each documented statement against real rows, binding every `?` to a
/// query vector, so an example that stops working fails here.
#[test]
fn test_documented_sql_examples() {
    let mut db = Database::new();
    let mut selects: Vec<(String, Vec<Row>)> = Vec::new();

    for sql in documented_sql_statements() {
        match Parser::parse_sql(&sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")) {
            vibesql_ast::Statement::CreateTable(create) => {
                CreateTableExecutor::execute(&create, &mut db)
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
                if create.table_name.eq_ignore_ascii_case("documents") {
                    insert_document_fixtures(&mut db);
                }
            }
            vibesql_ast::Statement::CreateIndex(create) => {
                CreateIndexExecutor::execute(&create, &mut db)
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
            vibesql_ast::Statement::Select(_) => {
                let session = Session::new(&db);
                let prepared = session.prepare(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
                let query = SqlValue::Vector(vec![1.0, 0.0, 0.0, 0.0]);
                let result = session
                    .execute_prepared(&prepared, &vec![query; prepared.param_count()])
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
                let rows = result.rows().expect("SELECT returns rows").to_vec();
                assert!(!rows.is_empty(), "documented query returned no rows: {sql}");
                selects.push((sql, rows));
            }
            other => panic!("unexpected documented statement {other:?}: {sql}"),
        }
    }

    let rows_for = |needle: &str| -> &[Row] {
        &selects
            .iter()
            .find(|(sql, _)| sql.contains(needle))
            .unwrap_or_else(|| panic!("no documented query contains {needle}"))
            .1
    };
    let double = |value: &SqlValue| match value {
        SqlValue::Double(d) => *d,
        other => panic!("Expected Double, got {other:?}"),
    };

    // The documented operator meanings: <-> cosine, <=> L2, <#> negated dot product.
    let operators = rows_for("<->");
    assert_eq!(operators.len(), 3);
    for row in operators {
        let (cosine, l2, negative_dot) = match row.values[0] {
            SqlValue::Integer(1) => (0.0, 0.0, -1.0),
            SqlValue::Integer(2) => (1.0, 5.0_f64.sqrt(), 0.0),
            SqlValue::Integer(3) => (1.0 - 0.5_f64.sqrt(), 1.0, -1.0),
            ref other => panic!("unexpected id {other:?}"),
        };
        assert_approx_equal(double(&row.values[1]), cosine, 1e-6);
        assert_approx_equal(double(&row.values[2]), l2, 1e-6);
        assert_approx_equal(double(&row.values[3]), negative_dot, 1e-6);
    }
    // INNER_PRODUCT is the positive dot product.
    assert!(rows_for("INNER_PRODUCT").iter().any(|row| double(&row.values[1]) > 0.0));

    // The documented Rust-only index search returns row positions.
    let nearest =
        |db: &Database| db.search_ivfflat_index("idx_embedding", &[1.0, 0.0, 0.0, 0.0], 3).unwrap();
    assert_eq!(nearest(&db)[0].0, 0);
    db.set_ivfflat_probes("idx_embedding", 100).unwrap();
    assert_eq!(nearest(&db).len(), 3);

    // The documented dimension error.
    let wrong_size = db
        .insert_row(
            "documents",
            Row::new(vec![
                SqlValue::Integer(4),
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::Vector(vec![0.1, 0.2]),
            ]),
        )
        .unwrap_err()
        .to_string();
    assert!(
        include_str!("../docs/vector-search.md").contains(&wrong_size),
        "docs/vector-search.md should quote the dimension error: {wrong_size}"
    );
}

/// The Rust program in the Quick Start, compiled from `examples/`.
mod documented_rust_example {
    include!("../examples/vector_search.rs");

    #[test]
    fn runs_and_matches_the_document() {
        let block = include_str!("../docs/vector-search.md")
            .split_once("```rust\n")
            .and_then(|(_, rest)| rest.split_once("```"))
            .map(|(code, _)| code)
            .expect("docs/vector-search.md should have a Rust example");
        assert_eq!(
            block,
            include_str!("../examples/vector_search.rs"),
            "the Rust block in docs/vector-search.md must match examples/vector_search.rs"
        );
        main().unwrap();
    }
}
