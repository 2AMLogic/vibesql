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
