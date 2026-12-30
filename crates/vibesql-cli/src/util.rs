/// Check if a database path represents an in-memory database.
/// SQLite uses ":memory:" as a special value for in-memory databases.
pub fn is_memory_database(path: &str) -> bool {
    path == ":memory:" || path == "file::memory:" || path.starts_with("file::memory:?")
}

/// What a statement means for auto-save.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveEffect {
    /// DDL or DML: save once no transaction is open.
    Modification,
    /// Ends a transaction or savepoint: save if that closed the transaction.
    TransactionEnd,
    /// Nothing to persist.
    None,
}

/// Classify `sql` for auto-save from the statement the executor parses, so
/// layout, comments, quoting and CTE prefixes cannot hide a write.
pub fn save_effect(sql: &str) -> SaveEffect {
    use vibesql_ast::Statement as S;

    // A statement that does not parse never executes.
    let Ok(statement) = vibesql_parser::parse_with_arena_fallback(sql) else {
        return SaveEffect::None;
    };
    match statement {
        // Includes REPLACE INTO and WITH ... INSERT.
        S::Insert(_)
        | S::Update(_)
        | S::Delete(_)
        | S::TruncateTable(_)
        | S::AlterTable(_)
        | S::AlterSequence(_)
        | S::AlterTrigger(_)
        | S::AlterCron(_)
        | S::CreateSchema(_)
        | S::CreateTable(_)
        | S::CreateView(_)
        | S::CreateIndex(_)
        | S::CreateTrigger(_)
        | S::CreateRole(_)
        | S::CreateDomain(_)
        | S::CreateSequence(_)
        | S::CreateType(_)
        | S::CreateCollation(_)
        | S::CreateCharacterSet(_)
        | S::CreateTranslation(_)
        | S::CreateAssertion(_)
        | S::CreateProcedure(_)
        | S::CreateFunction(_)
        | S::CreateCron(_)
        | S::DropSchema(_)
        | S::DropTable(_)
        | S::DropView(_)
        | S::DropIndex(_)
        | S::DropTrigger(_)
        | S::DropRole(_)
        | S::DropDomain(_)
        | S::DropSequence(_)
        | S::DropType(_)
        | S::DropCollation(_)
        | S::DropCharacterSet(_)
        | S::DropTranslation(_)
        | S::DropAssertion(_)
        | S::DropProcedure(_)
        | S::DropFunction(_)
        | S::DropCron(_) => SaveEffect::Modification,
        S::Commit(_) | S::Rollback(_) | S::RollbackToSavepoint(_) | S::ReleaseSavepoint(_) => {
            SaveEffect::TransactionEnd
        }
        _ => SaveEffect::None,
    }
}

/// Print a loud, fail-closed error when persisting the database fails.
///
/// Invariant (issues #5832, #5807 / PR #5850): a checkpoint/save failure must
/// NEVER be a quiet warning followed by exit 0. `WalState::checkpoint` only
/// truncates the WAL *after* the checkpoint file is durably written, so on
/// failure the WAL still holds every committed change — tell the user that
/// loudly, and the caller must propagate a non-zero exit code.
pub fn report_save_failure(path: &str, wal_active: bool, error: &anyhow::Error) {
    eprintln!("ERROR: failed to persist database to '{path}': {error}");
    if wal_active {
        let wal_path = crate::executor::wal::WalPaths::derive(path).wal_path;
        eprintln!(
            "ERROR: the write-ahead log at '{}' was left intact; committed changes \
             will be recovered on the next open. Do NOT delete the .wal file.",
            wal_path.display()
        );
    } else {
        eprintln!(
            "ERROR: recent changes are NOT durable on disk; the previous snapshot at \
             '{path}' was left untouched."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_memory_database_detection() {
        // Standard :memory: format
        assert!(is_memory_database(":memory:"));

        // URI format
        assert!(is_memory_database("file::memory:"));

        // URI format with parameters
        assert!(is_memory_database("file::memory:?cache=shared"));

        // Regular file paths should not be detected as memory
        assert!(!is_memory_database("test.db"));
        assert!(!is_memory_database("/path/to/database.db"));
        assert!(!is_memory_database("memory.db"));
        assert!(!is_memory_database(":memory")); // Missing trailing colon
    }

    #[test]
    fn save_effect_follows_the_parsed_statement() {
        for sql in [
            "truncate\ntable t",
            "/* a */ -- b\n TRUNCATE/**/TABLE t",
            "WITH src AS (SELECT 41 AS [a--b]) INSERT INTO t SELECT * FROM src",
            "WITH src AS (SELECT 1)\nDELETE FROM t",
            "REPLACE INTO t VALUES (1)",
        ] {
            assert_eq!(save_effect(sql), SaveEffect::Modification, "{sql}");
        }
        assert_eq!(save_effect("/* a */ COMMIT"), SaveEffect::TransactionEnd);
        assert_eq!(save_effect("SELECT ' INSERT '"), SaveEffect::None);
    }
}
