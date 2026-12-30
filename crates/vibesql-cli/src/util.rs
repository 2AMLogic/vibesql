/// Check if a database path represents an in-memory database.
/// SQLite uses ":memory:" as a special value for in-memory databases.
pub fn is_memory_database(path: &str) -> bool {
    path == ":memory:" || path == "file::memory:" || path.starts_with("file::memory:?")
}

/// Uppercase `sql` with comments removed and whitespace collapsed to single
/// spaces, so keyword checks don't depend on how a statement is laid out.
pub fn normalize_statement(sql: &str) -> String {
    let mut code = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut quote = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(end), _) => {
                if c == end {
                    quote = None;
                }
                code.push(c);
            }
            (None, '\'' | '"' | '`') => {
                quote = Some(c);
                code.push(c);
            }
            (None, '-') if chars.peek() == Some(&'-') => {
                chars.by_ref().find(|&c| c == '\n');
                code.push(' ');
            }
            (None, '/') if chars.peek() == Some(&'*') => {
                chars.next();
                let mut previous = ' ';
                chars.by_ref().find(|&c| {
                    let closed = previous == '*' && c == '/';
                    previous = c;
                    closed
                });
                code.push(' ');
            }
            (None, _) => code.push(c),
        }
    }
    code.split_whitespace().collect::<Vec<_>>().join(" ").to_uppercase()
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
    fn normalize_statement_ignores_layout_and_comments() {
        for sql in ["truncate\ntable t", "TRUNCATE\tTABLE t", "/* a */ -- b\n TRUNCATE/**/TABLE t"]
        {
            assert_eq!(normalize_statement(sql), "TRUNCATE TABLE T");
        }
        assert_eq!(normalize_statement("SELECT '-- x'"), "SELECT '-- X'");
    }
}
