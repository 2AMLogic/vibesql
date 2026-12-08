import { createFallbackEditor, type FallbackEditor } from '../editor/fallback-editor'
import { loadMonaco, type Monaco, type MonacoEditor } from '../editor/monaco-loader'
import { validateSql } from '../editor/validation'

type Editor = MonacoEditor | FallbackEditor

const SQL_KEYWORDS = [
  'WITH',
  'RECURSIVE',
  'SELECT',
  'FROM',
  'WHERE',
  'GROUP BY',
  'ORDER BY',
  'HAVING',
  'OVER',
  'PARTITION BY',
  'ROWS BETWEEN',
  'ROW_NUMBER',
  'RANK',
  'DENSE_RANK',
  'LAG',
  'LEAD',
  'EXPLAIN',
  'EXPLAIN QUERY PLAN',
  'JOIN',
  'INNER JOIN',
  'LEFT JOIN',
  'RIGHT JOIN',
  'FULL JOIN',
  'CROSS JOIN',
  'UNION',
  'UNION ALL',
  'INTERSECT',
  'EXCEPT',
  'ON',
  'LIMIT',
  'OFFSET',
  'INSERT',
  'UPDATE',
  'DELETE',
  'RETURNING',
  'CREATE TABLE',
  'CREATE INDEX',
  'CREATE VIEW',
  'DROP TABLE',
  'DROP INDEX',
  'DROP VIEW',
  'ALTER TABLE',
  'BEGIN TRANSACTION',
  'COMMIT',
  'ROLLBACK',
  'VALUES',
  'SET',
  'DISTINCT',
  'COUNT',
  'SUM',
  'AVG',
  'MIN',
  'MAX',
]

/**
 * Manages SQL editor lifecycle (instant nocturnal textarea at t=0ms → nocturnal Monaco editor).
 */
export class EditorManager {
  private editor: Editor
  private monacoInstance: Monaco | null = null
  private hasUpgradedEditors = false
  private upgradePromise: Promise<void> | null = null
  private onExecuteShortcut: (() => void) | null = null

  constructor(
    private editorContainer: HTMLElement,
    defaultSql: string
  ) {
    this.editor = createFallbackEditor(editorContainer, {
      value: defaultSql,
      placeholder: 'Enter SQL:1999 query... (Ctrl/Cmd + Enter to execute)',
    })

    // Ensure Ctrl/Cmd+Enter works immediately even before Monaco finishes loading
    this.editorContainer.addEventListener('keydown', (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && !this.hasUpgradedEditors) {
        e.preventDefault()
        this.onExecuteShortcut?.()
      }
    })
  }

  setExecuteShortcut(handler: () => void): void {
    this.onExecuteShortcut = handler
  }

  getEditor(): Editor {
    return this.editor
  }

  isUpgraded(): boolean {
    return this.hasUpgradedEditors
  }

  async upgradeToMonaco(getTableNames: () => string[], executeHandler: () => void): Promise<void> {
    this.onExecuteShortcut = executeHandler
    if (this.upgradePromise) return this.upgradePromise
    if (this.hasUpgradedEditors) return

    this.upgradePromise = (async (): Promise<void> => {
      this.hasUpgradedEditors = true

      const sqlEditor = await this.upgradeEditor(
        this.editorContainer,
        this.editor as FallbackEditor,
        {
          onDidChangeModelContent: (monaco, monacoEditor) => {
            this.applyValidationMarkers(monaco, monacoEditor)
          },
          onShortcuts: (monaco, monacoEditor) => {
            this.registerShortcuts(monaco, monacoEditor, () => this.onExecuteShortcut?.())
          },
        }
      )

      this.editor = sqlEditor
      this.monacoInstance = await loadMonaco()
      this.registerCompletions(this.monacoInstance, getTableNames)
      this.applyValidationMarkers(this.monacoInstance, sqlEditor)
    })()

    return this.upgradePromise
  }

  applyTheme(_mode: 'light' | 'dark'): void {
    if (!this.monacoInstance) return
    this.defineNocturnalTheme(this.monacoInstance)
    this.monacoInstance.editor?.setTheme?.('vibesql-night')
  }

  private defineNocturnalTheme(monaco: Monaco): void {
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const editorNs = monaco.editor as any
    if (!editorNs?.defineTheme) return
    editorNs.defineTheme('vibesql-night', {
      base: 'vs-dark',
      inherit: true,
      rules: [
        { token: 'keyword.sql', foreground: '3ee0e8', fontStyle: 'bold' },
        { token: 'keyword', foreground: '3ee0e8' },
        { token: 'number', foreground: 'ffa028' },
        { token: 'string.sql', foreground: 'e6c07b' },
        { token: 'string', foreground: 'e6c07b' },
        { token: 'comment', foreground: '6e7887' },
        { token: 'operator.sql', foreground: 'ffa028' },
      ],
      colors: {
        'editor.background': '#0b0e13',
        'editor.foreground': '#c6cdd6',
        'editorLineNumber.foreground': '#505a68',
        'editorLineNumber.activeForeground': '#ffa028',
        'editorCursor.foreground': '#ffa028',
        'editor.selectionBackground': '#232a36',
        'editor.lineHighlightBackground': '#10141b',
      },
    })
  }

  private async upgradeEditor(
    container: HTMLElement,
    fallbackEditor: FallbackEditor,
    callbacks: {
      onDidChangeModelContent?: (monaco: Monaco, editor: MonacoEditor) => void
      onShortcuts?: (monaco: Monaco, editor: MonacoEditor) => void
    }
  ): Promise<MonacoEditor> {
    const currentValue = fallbackEditor.getValue()
    const monaco = await loadMonaco()
    this.defineNocturnalTheme(monaco)

    fallbackEditor.destroy()
    container.innerHTML = ''

    const editor = monaco.editor.create(container, {
      value: currentValue,
      language: 'sql',
      theme: 'vibesql-night',
      readOnly: false,
      minimap: { enabled: false },
      automaticLayout: true,
      fontFamily:
        'ui-monospace, SFMono-Regular, JetBrains Mono, Menlo, Monaco, Consolas, "Liberation Mono", "Courier New", monospace',
      fontSize: 13,
      smoothScrolling: false,
      scrollBeyondLastLine: false,
      lineNumbers: 'on',
      padding: { top: 12, bottom: 12 },
    })

    monaco.editor.setTheme('vibesql-night')

    if (callbacks.onDidChangeModelContent) {
      editor.onDidChangeModelContent(() => {
        callbacks.onDidChangeModelContent!(monaco, editor)
      })
    }

    if (callbacks.onShortcuts) {
      callbacks.onShortcuts(monaco, editor)
    }

    return editor
  }

  private applyValidationMarkers(monaco: Monaco, editor: MonacoEditor): void {
    const model = editor.getModel()
    if (!model || !monaco.editor) return

    const sql = editor.getValue()
    const issues = validateSql(sql)
    const markers = issues.map(issue => {
      const start = model.getPositionAt(issue.offset)
      const end = model.getPositionAt(issue.offset + Math.max(issue.length, 1))

      return {
        severity: monaco.MarkerSeverity?.Error ?? 8,
        message: issue.message,
        startLineNumber: start.lineNumber,
        startColumn: start.column,
        endLineNumber: end.lineNumber,
        endColumn: end.column,
      }
    })

    monaco.editor.setModelMarkers(model, 'sql-validation', markers)
  }

  private registerCompletions(monaco: Monaco, getTableNames: () => string[]): void {
    if (!monaco.languages?.registerCompletionItemProvider) return

    monaco.languages.registerCompletionItemProvider('sql', {
      triggerCharacters: [' ', '.', '\n'],
      // eslint-disable-next-line @typescript-eslint/no-explicit-any
      provideCompletionItems(model: any, position: any) {
        const wordInfo = model.getWordUntilPosition(position)
        const range = {
          startLineNumber: position.lineNumber,
          endLineNumber: position.lineNumber,
          startColumn: wordInfo.startColumn,
          endColumn: wordInfo.endColumn,
        }

        const keywordSuggestions = SQL_KEYWORDS.filter(word =>
          word.toLowerCase().startsWith(wordInfo.word.toLowerCase())
        ).map(label => ({
          label,
          kind: monaco.languages.CompletionItemKind?.Keyword ?? 14,
          insertText: label,
          range,
        }))

        const tableSuggestions = getTableNames()
          .filter(table => table.toLowerCase().startsWith(wordInfo.word.toLowerCase()))
          .map(label => ({
            label,
            kind: monaco.languages.CompletionItemKind?.Field ?? 4,
            insertText: label,
            range,
          }))

        return {
          suggestions: [...keywordSuggestions, ...tableSuggestions],
        }
      },
    })
  }

  private registerShortcuts(monaco: Monaco, editor: MonacoEditor, execute: () => void): void {
    const KeyMod = monaco.KeyMod
    const KeyCode = monaco.KeyCode
    const ctrlEnter = KeyMod.CtrlCmd | KeyCode.Enter
    const ctrlSlash = KeyMod.CtrlCmd | KeyCode.Slash

    editor.addCommand(ctrlEnter, execute)
    editor.addCommand(ctrlSlash, () => {
      const action = editor.getAction('editor.action.commentLine')
      if (action) {
        action.run()
      }
    })

    editor.addCommand(KeyCode.Tab, () => {
      editor.trigger('keyboard', 'editor.action.indentLines', null)
    })
  }
}
