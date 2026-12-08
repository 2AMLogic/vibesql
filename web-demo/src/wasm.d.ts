// Type declarations for WASM module
// The WASM package is generated at build time and not available during standalone type checking
import type {
  ExecuteResult,
  ExplainOutput,
  QueryResult,
  StatementOutput,
  TableSchema,
} from './db/types'

declare module '*/vibesql_wasm.js' {
  export default function init(): Promise<void>
  export function set_locale(locale: string): void
  export function get_locale(): string
  export function get_locale_changed_message(localeName: string): string
  export class Database {
    constructor()
    static newWithPersistence(): Promise<Database>
    execute(sql: string): ExecuteResult
    query(sql: string): QueryResult
    run(sql: string): StatementOutput[]
    explain(sql: string): ExplainOutput
    list_tables(): string[]
    describe_table(table: string): TableSchema
    load_employees(): ExecuteResult
    load_northwind(): ExecuteResult
    version(): string
  }
}
