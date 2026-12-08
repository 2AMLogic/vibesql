/**
 * Type-safe interfaces for WASM database bindings
 */

/** Main database interface */
export interface Database {
  /** Execute DDL/DML statement (CREATE, INSERT, UPDATE, DELETE) */
  execute(sql: string): ExecuteResult

  /** Execute SELECT/WITH/EXPLAIN query and return results */
  query(sql: string): QueryResult

  /** Execute one or more `;`-separated SQL statements and return per-statement outputs */
  run(sql: string): StatementOutput[]

  /** Inspect query plan (SQLite EQP, physical tree, CTE sub-plans) and VM bytecode */
  explain(sql: string): ExplainOutput

  /** Get list of all table names */
  list_tables(): string[]

  /** Get schema information for a table */
  describe_table(table: string): TableSchema

  /** Load the Employees example database */
  load_employees(): ExecuteResult

  /** Load the Northwind example database */
  load_northwind(): ExecuteResult

  /** Get database version string */
  version(): string
}

/** Query execution result (SELECT / WITH / EXPLAIN) */
export interface QueryResult {
  columns: string[]
  rows: string[] // JSON strings from WASM
  row_count: number
}

/** Execute result (DDL/DML) */
export interface ExecuteResult {
  rows_affected: number
  message: string
}

/** Per-statement output returned by `Database.run(sql)` */
export interface StatementOutput {
  sql: string
  kind: 'query' | 'execute'
  columns: string[]
  rows: string[]
  row_count: number
  rows_affected: number
  message: string | null
}

/** Sub-plan for a `WITH [RECURSIVE]` CTE */
export interface CteExplainOutput {
  name: string
  recursive: boolean
  eqp: string
  plan_tree: string
}

/** Single VDBE-style virtual machine instruction */
export interface VmInstructionDto {
  addr: number
  opcode: string
  p1: number
  p2: number
  p3: number
  p4: string
  p5: number
  comment: string
}

/** Complete Glass-Box X-ray payload returned by `Database.explain(sql)` */
export interface ExplainOutput {
  supported: boolean
  target_sql: string
  eqp: string
  plan_tree: string
  plan_json: string
  cte_plans: CteExplainOutput[]
  bytecode: VmInstructionDto[]
  message: string | null
}

/** Table schema metadata */
export interface TableSchema {
  name: string
  columns: ColumnInfo[]
}

/** Column metadata */
export interface ColumnInfo {
  name: string
  data_type: string
  nullable: boolean
}

/** SQL value types */
export type SqlValue = string | number | boolean | null

/** WASM module interface */
export interface WasmModule {
  /** Initialize WASM (must be called first) */
  default(): Promise<void>

  /** Database constructor */
  Database: {
    new (): Database
    newWithPersistence(): Promise<Database>
  }

  /** Set the locale for localized error messages (optional, requires i18n feature) */
  set_locale?: (locale: string) => void

  /** Get the current locale (optional, requires i18n feature) */
  get_locale?: () => string

  /** Get a localized "language changed" confirmation message (optional, requires i18n feature) */
  get_locale_changed_message?: (localeName: string) => string
}
