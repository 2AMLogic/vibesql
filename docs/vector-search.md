# Vector Search

VibeSQL has a `VECTOR(n)` data type, distance functions and distance operators for
similarity search over embeddings. In the local Rust executor, you can bind vector
values to prepared statements for both writes and searches.

## Current Support

| Task | How |
|------|-----|
| Create `VECTOR(n)` columns and IVFFlat indexes | SQL |
| Insert or update a vector | Local Rust executor: bind a dimension-matching `SqlValue::Vector` to `?` in an `INSERT` or `UPDATE` |
| Search with a query vector | Rust: bind `SqlValue::Vector` to a `?` placeholder in a `SELECT` |

The following are **not supported**:

- Writing a vector in SQL text. Strings such as `'[0.1, 0.2]'`, `CAST` to
  `VECTOR` and bracket literals such as `[0.1, 0.2]` all fail.
- `$1`-style placeholders in `PreparedStatement`. Use `?`.
- Sending a vector from the `vibesql` CLI, the HTTP API, the PostgreSQL wire
  protocol, the Python bindings or the TypeScript client.

## Quick Start

This program inserts two vectors into a `VECTOR(4)` column, updates the second
vector and searches for the closest match. Run [the example](../examples/vector_search.rs)
with `cargo run -p vibesql --example vector_search`.

```rust
use vibesql::{
    ast::Statement,
    executor::{CreateTableExecutor, PreparedExecutionResult, Session, SessionMut},
    parser::Parser,
    storage::Database,
    types::SqlValue,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = Database::new();

    let ddl = "CREATE TABLE documents (
        id INTEGER PRIMARY KEY,
        content TEXT,
        category TEXT,
        embedding VECTOR(4) NOT NULL
    )";
    let Statement::CreateTable(create) = Parser::parse_sql(ddl).map_err(|e| e.message)? else {
        return Err("expected CREATE TABLE".into());
    };
    CreateTableExecutor::execute(&create, &mut db)?;

    let mut writer = SessionMut::new(&mut db);
    let insert = writer.prepare(
        "INSERT INTO documents (id, content, category, embedding) VALUES (?, ?, 'technology', ?)",
    )?;
    for (id, content, embedding) in
        [(1, "Hello world", vec![0.1, 0.2, 0.3, 0.4]), (2, "Goodbye", vec![0.9, 0.1, 0.0, 0.0])]
    {
        writer.execute_prepared_mut(
            &insert,
            &[
                SqlValue::Integer(id),
                SqlValue::Varchar(content.into()),
                SqlValue::Vector(embedding),
            ],
        )?;
    }

    let update = writer.prepare("UPDATE documents SET embedding = ? WHERE id = ?")?;
    writer.execute_prepared_mut(
        &update,
        &[SqlValue::Vector(vec![0.15, 0.25, 0.35, 0.45]), SqlValue::Integer(2)],
    )?;

    // Search by binding the query vector to `?`.
    let session = Session::new(&db);
    let search = session.prepare(
        "SELECT id, content, COSINE_DISTANCE(embedding, ?) AS distance
         FROM documents
         ORDER BY distance, id
         LIMIT 10",
    )?;
    let query = SqlValue::Vector(vec![0.15, 0.25, 0.35, 0.45]);
    let result = session.execute_prepared(&search, &[query])?;
    let PreparedExecutionResult::Select(found) = result else {
        return Err("expected rows".into());
    };
    for row in &found.rows {
        println!("{:?}", row.values);
    }
    assert_eq!(found.rows.len(), 2);
    assert_eq!(found.rows[0].values[0], SqlValue::Integer(2));

    Ok(())
}
```

The SQL examples below use this `documents` table. A `?` stands for a query
vector bound from Rust, as in the program above.

## Vector Data Type

### Creating Vector Columns

Vectors are fixed-dimension arrays of 32-bit floats:

```sql
-- Specify dimensions in the type
CREATE TABLE documents (
  id INTEGER PRIMARY KEY,
  content TEXT,
  category TEXT,
  embedding VECTOR(4) NOT NULL
);

-- Real embeddings are longer
CREATE TABLE items (
  id INTEGER PRIMARY KEY,
  embedding VECTOR(1536)  -- OpenAI ada-002 embeddings
);

-- Common embedding dimensions:
-- VECTOR(384)   - sentence-transformers/all-MiniLM-L6-v2
-- VECTOR(768)   - BERT base
-- VECTOR(1024)  - BERT large
-- VECTOR(1536)  - OpenAI text-embedding-ada-002
-- VECTOR(3072)  - OpenAI text-embedding-3-large
```

### Storing Vectors

In the local Rust executor, prepare an `INSERT` or `UPDATE` with `SessionMut` and
bind a `SqlValue::Vector` to the embedding's `?` placeholder. For a `VECTOR(n)`
column, the vector must contain exactly `n` values. The [Quick Start](#quick-start)
shows both writes.

You can also insert a row through the Rust storage API with `Database::insert_row`.
Supply one value per column in table order. This method checks the number of values,
`NOT NULL` and the vector dimension. For example, inserting a 2-dimensional vector
in the `VECTOR(4)` column produces this error.

```text
Type mismatch in column 'embedding': expected VECTOR(4), got VECTOR(2)
```

`insert_row` does **not** reject a duplicate `PRIMARY KEY`, so keep IDs unique in
your application when using this method.

## Distance Functions

```sql
-- Cosine distance (0 = identical, 2 = opposite)
SELECT id, COSINE_DISTANCE(embedding, ?) FROM documents;

-- Euclidean (L2) distance
SELECT id, L2_DISTANCE(embedding, ?) FROM documents;

-- Inner (dot) product: positive, so larger means more similar
SELECT id, INNER_PRODUCT(embedding, ?) FROM documents;
```

Both arguments must be vectors of the same dimension. If either is `NULL`, the
result is `NULL`.

## Distance Operators

```sql
SELECT id,
       embedding <-> ? AS cosine_distance,
       embedding <=> ? AS l2_distance,
       embedding <#> ? AS negative_inner_product
FROM documents;
```

Note that `<->` and `<=>` are the other way round from pgvector, where `<->` is L2
distance and `<=>` is cosine distance.

`<#>` is the *negative* of `INNER_PRODUCT`, so ascending order puts the most
similar rows first.

## Utility Functions

```sql
-- Number of dimensions, and L2 norm
SELECT id, VECTOR_DIMS(embedding), VECTOR_NORM(embedding) FROM documents;
```

There is no SQL function to normalize a vector.

## Similarity Search Patterns

### Basic K-Nearest Neighbors

```sql
SELECT id, content,
       COSINE_DISTANCE(embedding, ?) AS distance
FROM documents
ORDER BY distance, id
LIMIT 10;
```

`NULL` sorts first in ascending order. If your vector column is nullable, add
`WHERE embedding IS NOT NULL` so that rows without a vector do not fill the result.

### Filtered Search

```sql
-- Semantic search within a category
SELECT id, content,
       COSINE_DISTANCE(embedding, ?) AS distance
FROM documents
WHERE category = 'technology'
ORDER BY distance, id
LIMIT 10;
```

### Hybrid Search (Vector + Full-Text)

```sql
-- Filter by keyword, then rank the matching documents by vector distance
SELECT id, content,
       COSINE_DISTANCE(embedding, ?) AS distance
FROM documents
WHERE MATCH(content) AGAINST('machine learning')
ORDER BY distance ASC, id ASC
LIMIT 10;
```

Bind the query embedding to `?` as a vector value (`SqlValue::Vector` in the Rust
API); `COSINE_DISTANCE` does not accept a JSON string.

`MATCH ... AGAINST` currently provides a Boolean keyword filter, not a
relevance score: in the default natural-language mode, a row is kept if it
contains any of the search terms (stopwords are ignored). Vector distance alone
determines the ranking, and `id` breaks ties so that `LIMIT` is deterministic.
`CREATE FULLTEXT INDEX` is unsupported. Ranked full-text search is planned in
[#6775](https://github.com/2AMLogic/vibesql/issues/6775).

### Threshold-Based Search

```sql
-- Find all documents within a distance threshold; bind the same vector twice
SELECT id, content
FROM documents
WHERE COSINE_DISTANCE(embedding, ?) < 0.5
ORDER BY COSINE_DISTANCE(embedding, ?);
```

## Indexing (IVFFlat)

```sql
CREATE INDEX idx_embedding ON documents
  USING ivfflat (embedding vector_cosine_ops)
  WITH (lists = 100);
```

The operator class is `vector_cosine_ops`, `vector_l2_ops` or `vector_ip_ops`.

**SQL queries do not use this index.** `ORDER BY ... LIMIT` computes the distance
for every row that passes the `WHERE` clause, so results are exact and query time
grows with the table.

The index is searched only through the Rust storage API:

- `Database::search_ivfflat_index(index_name, &query, k)` takes the query as
  `f64` values and returns up to `k` approximate neighbors as
  `(row position, distance)` pairs. A row position is not the primary key.
- `Database::set_ivfflat_probes(index_name, probes)` sets the number of clusters
  searched (default: 1). More probes give better recall and slower searches.
  There is no SQL setting for this; `SET ivfflat.probes` is a parse error.

`lists` is the number of clusters; `sqrt(rows)` is a common starting point. There
is no minimum row count for creating the index. Clusters are computed from the
rows present at creation, so load your data first.

## Normalization

VibeSQL does not normalize vectors. If you want unit vectors, normalize them in
your application before storing them, and normalize the query vector too. For unit
vectors, `<#>` ranks rows in the same order as cosine distance and is cheaper to
compute.

## Integrations

The Python bindings, the TypeScript client, the HTTP API and the PostgreSQL wire
protocol **cannot store or search vectors**:

- Python rejects a `list` parameter, and `str(embedding)` is bound as text.
- The TypeScript client sends parameters as SQL text, so a vector arrives as a
  string.
- The HTTP API rejects array parameters.
- Wire protocol parameters are not converted to vectors.

For retrieval-augmented generation (RAG), generate embeddings with your model,
then store and search them from a Rust process as in [Quick Start](#quick-start).

## Best Practices

- Use the native dimension of your embedding model
- Don't truncate or pad vectors - this hurts accuracy
- Higher dimensions make each distance computation slower

## Limitations

- Vector parameters for `INSERT`, `UPDATE` and `SELECT` are supported only in the
  local Rust executor. SQL text and client SDKs cannot supply vector values
  (see [Current Support](#current-support)).
- `n` in `VECTOR(n)` must be at least 1. The only upper bound enforced is that `n` fits
  in 32 bits
- Vectors are stored as 32-bit floats (not 64-bit)
- SQL queries always scan; they do not use IVFFlat indexes
