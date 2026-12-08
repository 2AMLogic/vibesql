import { initTheme } from '../theme'
import { initDatabase } from '../db/wasm'
import type { Database } from '../db/types'
import { DatabaseManager } from './database-manager'
import { EditorManager } from './editor-manager'
import { GlassBoxInspector } from '../components/GlassBoxInspector'
import { TORTURE_PRESETS } from '../data/torture-presets'
import { loadMonaco } from '../editor/monaco-loader'

export interface LayoutElements {
  editorContainer: HTMLDivElement | null
  resultsContainer: HTMLDivElement | null
  runButton: HTMLButtonElement | null
}

export interface AppComponents {
  theme: ReturnType<typeof initTheme>
  database: DatabaseManager
  editor: EditorManager
  inspector: GlassBoxInspector
  layout: LayoutElements
  wasmLoadMs: number
}

export function getLayoutElements(): LayoutElements {
  return {
    editorContainer: document.querySelector<HTMLDivElement>('#editor'),
    resultsContainer: document.querySelector<HTMLDivElement>('#results'),
    runButton: document.querySelector<HTMLButtonElement>('#execute-btn'),
  }
}

async function safeInitDatabase(): Promise<Database | null> {
  try {
    return await initDatabase()
  } catch (error) {
    console.warn('WASM database unavailable, SQL execution disabled.', error)
    return null
  }
}

export function setupThemeSync(
  theme: ReturnType<typeof initTheme>,
  applyTheme: (mode: 'light' | 'dark') => void
): void {
  applyTheme(theme.current)
}

/**
 * Initialize the nocturnal Glass-Box Console with zero fullscreen modal delay.
 * Renders the SQL editor and Glass-Box inspector immediately at t=0ms while loading WASM in parallel.
 */
export async function initializeApp(): Promise<AppComponents> {
  const theme = initTheme()
  const layout = getLayoutElements()

  if (!layout.editorContainer) {
    throw new Error('Failed to find #editor container')
  }
  if (!layout.resultsContainer) {
    throw new Error('Failed to find #results container')
  }

  const defaultSql = TORTURE_PRESETS[0].sql
  const editorManager = new EditorManager(layout.editorContainer, defaultSql)
  const inspector = new GlassBoxInspector(layout.resultsContainer)

  const wasmStart = performance.now()
  const [database] = await Promise.all([
    safeInitDatabase(),
    loadMonaco().catch(err => {
      console.warn('Monaco preload deferred:', err)
    }),
  ])
  const wasmLoadMs = performance.now() - wasmStart

  const databaseManager = new DatabaseManager(database)

  return {
    theme,
    database: databaseManager,
    editor: editorManager,
    inspector,
    layout,
    wasmLoadMs,
  }
}
