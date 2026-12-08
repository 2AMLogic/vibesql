import type { Database, ExplainOutput, StatementOutput } from '../db/types'
import type { MonacoEditor } from '../editor/monaco-loader'
import type { FallbackEditor } from '../editor/fallback-editor'
import type { ExecutionSnapshot, GlassBoxInspector } from '../components/GlassBoxInspector'

type Editor = MonacoEditor | FallbackEditor

/**
 * Strip leading SQL `--` line comments and `/* ... *\/` block comments to classify a statement
 * when falling back to legacy single-statement `query()` / `execute()` mocks.
 */
export function isReadQuerySql(sql: string): boolean {
  const stripped = sql
    .replace(/\/\*[\s\S]*?\*\//g, ' ')
    .replace(/--[^\n]*/g, ' ')
    .trim()
  return /^(?:SELECT|WITH|VALUES|EXPLAIN|SHOW|DESCRIBE)\b/i.test(stripped)
}

/**
 * Execute a SQL script (single or multi-statement, CTEs, DML, DDL, EXPLAIN) and collect its
 * `ExplainExecutor` Glass-Box snapshot (`eqp`, `plan_tree`, `cte_plans`, `bytecode`).
 */
export function executeSqlWithGlassBox(database: Database, sql: string): ExecutionSnapshot {
  const trimmed = sql.trim()
  const startTime = performance.now()

  const runExplain = (): ExplainOutput | null => {
    if (typeof database.explain !== 'function') {
      return null
    }
    try {
      return database.explain(trimmed)
    } catch {
      return null
    }
  }

  try {
    let outputs: StatementOutput[]
    if (typeof database.run === 'function') {
      outputs = database.run(trimmed)
    } else if (isReadQuerySql(trimmed)) {
      const qr = database.query(trimmed)
      outputs = [
        {
          sql: trimmed,
          kind: 'query',
          columns: qr.columns,
          rows: qr.rows,
          row_count: qr.row_count,
          rows_affected: 0,
          message: null,
        },
      ]
    } else {
      const er = database.execute(trimmed)
      outputs = [
        {
          sql: trimmed,
          kind: 'execute',
          columns: [],
          rows: [],
          row_count: 0,
          rows_affected: er.rows_affected,
          message: er.message,
        },
      ]
    }

    const elapsedMs = performance.now() - startTime
    // Run ExplainExecutor after script execution so newly-created indexes/views/tables in a
    // multi-statement script (e.g. `CREATE INDEX ...; SELECT ...;`) are visible to the planner!
    const explain = runExplain()

    return {
      sql: trimmed,
      elapsedMs,
      outputs,
      explain,
      error: null,
    }
  } catch (err) {
    const elapsedMs = performance.now() - startTime
    const message = err instanceof Error ? err.message : String(err)
    return {
      sql: trimmed,
      elapsedMs,
      outputs: [],
      explain: runExplain(),
      error: message,
    }
  }
}

/**
 * Creates a query execution handler wired to the nocturnal `GlassBoxInspector`.
 */
export function createExecutionHandler(
  getEditor: () => Editor,
  getDatabase: () => Database | null,
  inspector: GlassBoxInspector,
  refreshTables: () => void
): () => void {
  return (): void => {
    const sql = getEditor().getValue().trim()
    if (!sql) {
      return
    }

    const database = getDatabase()
    if (!database) {
      inspector.update({
        sql,
        elapsedMs: 0,
        outputs: [],
        explain: null,
        error: 'WASM database engine is still initializing. Retry in a moment.',
      })
      return
    }

    const snapshot = executeSqlWithGlassBox(database, sql)
    inspector.update(snapshot)
    if (!snapshot.error) {
      refreshTables()
    }
  }
}
