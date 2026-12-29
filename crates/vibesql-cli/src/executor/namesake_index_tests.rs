//! Issue #6979: a runtime lookup for a `main` index must not read a same-named
//! index of an attached or TEMP schema. A `main` index's storage key is its
//! bare name, which name resolution gives to the namesake.

use super::SqlExecutor;

/// Where the same-named index lives.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Namesake {
    Attached,
    Temp,
}

const NAMESAKES: [Namesake; 2] = [Namesake::Attached, Namesake::Temp];

struct Fixture {
    ex: SqlExecutor,
    /// Spelling that reaches the namesake's table.
    other: &'static str,
    _dir: tempfile::TempDir,
}

fn run(ex: &mut SqlExecutor, sql: &str) -> Vec<Vec<String>> {
    ex.execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
        .into_iter()
        .map(|row| row.into_iter().map(|v| v.unwrap_or_else(|| "NULL".to_string())).collect())
        .collect()
}

fn column(ex: &mut SqlExecutor, sql: &str) -> Vec<String> {
    run(ex, sql).into_iter().map(|mut row| row.remove(0)).collect()
}

/// `main.m_t(x)` plus a second table holding `7`, and the two `CREATE INDEX`
/// statements (`{main}` / `{other}` shaped by the caller) in either order.
fn fixture(namesake: Namesake, main_index: &str, other_index: &str, other_first: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let mut ex = SqlExecutor::new(None).unwrap();
    run(&mut ex, "CREATE TABLE m_t(x INTEGER)");
    let other = match namesake {
        Namesake::Attached => {
            let path = dir.path().join("a.vbsql");
            run(&mut ex, &format!("ATTACH '{}' AS aux", path.display()));
            run(&mut ex, "CREATE TABLE aux.a_t(x INTEGER)");
            "aux.a_t"
        }
        Namesake::Temp => {
            run(&mut ex, "CREATE TEMP TABLE a_t(x INTEGER)");
            "temp.a_t"
        }
    };
    // `CREATE INDEX ... ON a_t` resolves the attached or TEMP table.
    let mut statements = [main_index, other_index];
    if other_first {
        statements.reverse();
    }
    for sql in statements {
        run(&mut ex, sql);
    }
    run(&mut ex, &format!("INSERT INTO {other} VALUES (7)"));
    Fixture { ex, other, _dir: dir }
}

const MAIN_PLAIN: &str = "CREATE INDEX same ON m_t(x)";
const MAIN_UNIQUE: &str = "CREATE UNIQUE INDEX same ON m_t(x)";
const OTHER_PLAIN: &str = "CREATE INDEX same ON a_t(x)";
const OTHER_UNIQUE: &str = "CREATE UNIQUE INDEX same ON a_t(x)";

#[test]
fn test_select_reads_the_selected_tables_index() {
    for namesake in NAMESAKES {
        for other_first in [false, true] {
            let mut f = fixture(namesake, MAIN_PLAIN, OTHER_PLAIN, other_first);
            run(&mut f.ex, "INSERT INTO m_t VALUES (1), (2), (7)");
            let ctx = format!("{namesake:?}, other_first={other_first}");

            for sql in [
                "SELECT x FROM m_t WHERE x = 2",
                "SELECT x FROM main.m_t WHERE x = 2",
                "SELECT x FROM m_t INDEXED BY same WHERE x = 2",
                "SELECT x FROM main.m_t INDEXED BY same WHERE x = 2",
            ] {
                assert_eq!(column(&mut f.ex, sql), ["2"], "{sql} ({ctx})");
            }
            assert_eq!(column(&mut f.ex, "SELECT x FROM m_t ORDER BY x"), ["1", "2", "7"], "{ctx}");
            assert_eq!(
                column(&mut f.ex, "SELECT x FROM m_t WHERE x > 1 ORDER BY x"),
                ["2", "7"],
                "{ctx}"
            );

            // The index path stays usable, reported under the index's own name.
            for sql in [
                "EXPLAIN QUERY PLAN SELECT x FROM m_t WHERE x = 2",
                "EXPLAIN QUERY PLAN SELECT x FROM m_t INDEXED BY same WHERE x = 2",
            ] {
                let plan = column(&mut f.ex, sql).join("\n");
                assert!(plan.contains("INDEX same "), "{sql} ({ctx}): {plan}");
                assert!(!plan.contains("main."), "{sql} ({ctx}): {plan}");
            }
        }
    }
}

#[test]
fn test_update_enforces_the_main_unique_index() {
    for namesake in NAMESAKES {
        for other_first in [false, true] {
            let mut f = fixture(namesake, MAIN_UNIQUE, OTHER_PLAIN, other_first);
            run(&mut f.ex, "INSERT INTO m_t VALUES (1), (2)");

            let err = f.ex.execute("UPDATE main.m_t SET x = 2 WHERE x + 0 = 1").unwrap_err();
            assert!(err.to_string().contains("UNIQUE constraint failed"), "{err}");
            assert_eq!(column(&mut f.ex, "SELECT x FROM m_t ORDER BY x + 0"), ["1", "2"]);
            let other = f.other;
            assert_eq!(column(&mut f.ex, &format!("SELECT x FROM {other}")), ["7"]);
        }
    }
}

#[test]
fn test_insert_ignores_the_namesakes_uniqueness() {
    for namesake in NAMESAKES {
        for other_first in [false, true] {
            let mut f = fixture(namesake, MAIN_PLAIN, OTHER_UNIQUE, other_first);
            run(&mut f.ex, "INSERT INTO m_t VALUES (1), (2)");
            run(&mut f.ex, "INSERT OR IGNORE INTO m_t VALUES (7)");
            run(&mut f.ex, "INSERT INTO m_t VALUES (7)");

            assert_eq!(column(&mut f.ex, "SELECT x FROM m_t ORDER BY x + 0"), ["1", "2", "7", "7"]);
            let other = f.other;
            assert_eq!(column(&mut f.ex, &format!("SELECT x FROM {other}")), ["7"]);
        }
    }
}

#[test]
fn test_conflict_resolution_uses_the_main_unique_index() {
    for namesake in NAMESAKES {
        let mut f = fixture(namesake, MAIN_UNIQUE, OTHER_PLAIN, false);
        run(&mut f.ex, "INSERT INTO m_t VALUES (1), (2)");

        assert!(f.ex.execute("INSERT INTO m_t VALUES (1)").is_err());
        assert!(f.ex.execute("INSERT INTO m_t VALUES (5), (5)").is_err());
        run(&mut f.ex, "INSERT OR IGNORE INTO m_t VALUES (1)");
        run(&mut f.ex, "INSERT OR REPLACE INTO m_t VALUES (2)");
        run(&mut f.ex, "INSERT INTO m_t VALUES (1) ON CONFLICT(x) DO UPDATE SET x = 3");
        assert_eq!(
            column(&mut f.ex, "SELECT x FROM m_t ORDER BY x + 0"),
            ["2", "3"],
            "{namesake:?}"
        );
        assert!(f.ex.execute("UPDATE OR ABORT m_t SET x = 2 WHERE x + 0 = 3").is_err());
    }
}

#[test]
fn test_unique_expression_index_keeps_its_name_and_batch_keys() {
    for namesake in NAMESAKES {
        let mut f = fixture(namesake, "CREATE UNIQUE INDEX same ON m_t(x + 1)", OTHER_PLAIN, false);
        let err = f.ex.execute("INSERT INTO m_t VALUES (5), (5)").unwrap_err();
        assert!(err.to_string().contains("index 'same'"), "{namesake:?}: {err}");
        assert!(column(&mut f.ex, "SELECT x FROM m_t").is_empty(), "{namesake:?}");
    }
}

#[test]
fn test_partial_index_predicate_follows_its_own_index() {
    for namesake in NAMESAKES {
        for other_first in [false, true] {
            // A partial `main` index must not answer for rows it omits.
            let mut f = fixture(
                namesake,
                "CREATE INDEX same ON m_t(x) WHERE x > 0",
                OTHER_PLAIN,
                other_first,
            );
            run(&mut f.ex, "INSERT INTO m_t VALUES (-1), (2)");
            let ctx = format!("{namesake:?}, other_first={other_first}");
            assert_eq!(column(&mut f.ex, "SELECT x FROM m_t WHERE x = -1"), ["-1"], "{ctx}");
            assert_eq!(column(&mut f.ex, "SELECT count(*) FROM m_t WHERE x = 2"), ["1"], "{ctx}");
            assert_eq!(
                column(&mut f.ex, "SELECT -1 IN (SELECT x FROM m_t)"),
                column(&mut f.ex, "SELECT 1"),
                "{ctx}"
            );
            assert!(f.ex.execute("SELECT x FROM m_t INDEXED BY same WHERE x = -1").is_err());

            // A partial namesake's predicate must not gate the `main` index.
            let mut f = fixture(
                namesake,
                MAIN_PLAIN,
                "CREATE INDEX same ON a_t(x) WHERE x > 100",
                other_first,
            );
            run(&mut f.ex, "INSERT INTO m_t VALUES (-1), (2)");
            assert_eq!(
                column(&mut f.ex, "SELECT x FROM m_t INDEXED BY same WHERE x = 2"),
                ["2"],
                "{ctx}"
            );
        }
    }
}

#[test]
fn test_indexed_queries_agree_with_scans_after_dml() {
    for namesake in NAMESAKES {
        for other_first in [false, true] {
            let mut f = fixture(namesake, MAIN_PLAIN, OTHER_PLAIN, other_first);
            let other = f.other;
            for sql in [
                "INSERT INTO m_t VALUES (1), (2), (3)",
                "UPDATE m_t SET x = 20 WHERE x = 2",
                "DELETE FROM m_t WHERE x = 3",
            ] {
                run(&mut f.ex, sql);
                for table in ["m_t", other] {
                    for key in [1, 2, 3, 7, 20] {
                        let indexed =
                            column(&mut f.ex, &format!("SELECT x FROM {table} WHERE x = {key}"));
                        let scanned = column(
                            &mut f.ex,
                            &format!("SELECT x FROM {table} WHERE x + 0 = {key}"),
                        );
                        assert_eq!(indexed, scanned, "{table} x={key} after {sql} ({namesake:?})");
                    }
                }
            }
        }
    }
}

#[test]
fn test_explicit_index_name_resolution_is_unchanged() {
    let mut f = fixture(Namesake::Temp, MAIN_PLAIN, OTHER_UNIQUE, false);
    // Unqualified DROP INDEX still resolves to the TEMP index first.
    run(&mut f.ex, "DROP INDEX same");
    run(&mut f.ex, "INSERT INTO temp.a_t VALUES (7)");
    run(&mut f.ex, "INSERT INTO m_t VALUES (2)");
    assert_eq!(column(&mut f.ex, "SELECT x FROM m_t INDEXED BY same WHERE x = 2"), ["2"]);
    run(&mut f.ex, "DROP INDEX same");
    assert!(f.ex.execute("DROP INDEX same").is_err());
}
