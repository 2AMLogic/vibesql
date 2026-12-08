import type { ExplainOutput, StatementOutput } from '../db/types'

export type GlassBoxTab = 'result' | 'plan' | 'bytecode'

export interface ExecutionSnapshot {
  sql: string
  elapsedMs: number
  outputs: StatementOutput[]
  explain: ExplainOutput | null
  error: string | null
}

const MAX_RENDERED_ROWS = 500

function escapeHtml(str: string): string {
  return str
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;')
}

function parseRowJson(rowStr: string): unknown[] {
  try {
    const parsed: unknown = JSON.parse(rowStr)
    return Array.isArray(parsed) ? parsed : [parsed]
  } catch {
    return [rowStr]
  }
}

function highlightEqpLine(line: string): string {
  const escaped = escapeHtml(line)
  if (escaped === 'QUERY PLAN') {
    return `<span class="text-fog-400 font-semibold">${escaped}</span>`
  }
  return escaped
    .replace(
      /\b(SEARCH\b[^(\n]*?\bUSING (?:COVERING )?INDEX\s+\S+)/g,
      '<span class="text-neon-orange font-semibold">$1</span>'
    )
    .replace(
      /\b(SEARCH\b[^(\n]*?\bUSING INTEGER PRIMARY KEY)/g,
      '<span class="text-neon-orange font-semibold">$1</span>'
    )
    .replace(/\b(SCAN\s+\S+)/g, '<span class="text-neon-cyan">$1</span>')
    .replace(
      /\b(COMPOUND QUERY|LEFT-MOST SUBQUERY|UNION ALL|UNION|INTERSECT|EXCEPT|CO-ROUTINE\s+\S+|MULTI-INDEX OR|CORRELATED SCALAR SUBQUERY\s+\d+)/g,
      '<span class="text-neon-cyan font-semibold">$1</span>'
    )
    .replace(
      /\b(USE TEMP B-TREE FOR [A-Z ]+)/g,
      '<span class="text-neon-orange">$1</span>'
    )
}

function opcodeBadgeClass(opcode: string): string {
  switch (opcode) {
    case 'SeekGE':
    case 'SeekGT':
    case 'SeekLE':
    case 'SeekLT':
    case 'SeekRowid':
    case 'IdxGE':
    case 'IdxRowid':
      return 'text-neon-orange font-semibold'
    case 'OpenRead':
    case 'OpenWrite':
    case 'Rewind':
    case 'Transaction':
      return 'text-neon-cyan font-semibold'
    case 'Init':
    case 'Goto':
    case 'Next':
    case 'Halt':
      return 'text-neon-orange'
    case 'ResultRow':
    case 'Column':
      return 'text-white font-semibold'
    default:
      return 'text-fog-200'
  }
}

/**
 * Nocturnal Glass-Box Inspector component.
 *
 * Provides instant hard-cut switching (`transition: none`) between:
 * - `[ RESULT ]`          — executed SQL result tables & DDL/DML telemetry
 * - `[ QUERY PLAN / EQP ]` — `vibesql_executor::ExplainExecutor` SQLite EQP, CTE sub-plans & physical operator tree
 * - `[ VM BYTECODE ]`      — VDBE-style virtual machine instruction table
 */
export class GlassBoxInspector {
  private activeTab: GlassBoxTab = 'result'
  private snapshot: ExecutionSnapshot | null = null

  constructor(private container: HTMLElement) {
    this.render()
  }

  setTab(tab: GlassBoxTab): void {
    this.activeTab = tab
    this.render()
  }

  getActiveTab(): GlassBoxTab {
    return this.activeTab
  }

  update(snapshot: ExecutionSnapshot): void {
    this.snapshot = snapshot
    if (snapshot.error) {
      this.activeTab = 'result'
    }
    this.render()
  }

  private render(): void {
    const snap = this.snapshot
    const opCount = snap?.explain?.supported ? snap.explain.bytecode.length : 0
    const rowSummary = this.computeRowSummary(snap)

    const tabBtn = (id: GlassBoxTab, label: string, badge?: string): string => {
      const active = this.activeTab === id
      const cls = active ? 'glass-tab glass-tab--active' : 'glass-tab'
      const badgeHtml = badge
        ? `<span class="ml-1.5 text-[10px] ${active ? 'text-neon-cyan' : 'text-fog-400'}">${escapeHtml(badge)}</span>`
        : ''
      return `<button type="button" data-glass-tab="${id}" role="tab" aria-selected="${active}" class="hard-cut ${cls}">[ ${escapeHtml(label)} ]${badgeHtml}</button>`
    }

    const hasCopyableQuery =
      snap && !snap.error && snap.outputs.some(o => o.kind === 'query' && o.columns.length > 0)

    this.container.innerHTML = `
      <div class="space-y-3">
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-night-700 pb-3">
          <div class="flex flex-wrap items-center gap-1.5" role="tablist" aria-label="Glass-Box SQL inspector views">
            ${tabBtn('result', 'RESULT', rowSummary)}
            ${tabBtn('plan', 'QUERY PLAN / EQP', snap?.explain?.cte_plans?.length ? `+${snap.explain.cte_plans.length} CTE` : undefined)}
            ${tabBtn('bytecode', 'VM BYTECODE', opCount > 0 ? `${opCount} OPS` : undefined)}
          </div>
          <div class="flex items-center gap-3 font-mono text-xs text-fog-400">
            ${snap ? `<span>${snap.elapsedMs.toFixed(2)} ms</span>` : '<span>READY</span>'}
            ${
              hasCopyableQuery
                ? '<button type="button" id="glass-copy-tsv" class="hard-cut rounded border border-night-700 bg-night-950 px-2 py-1 text-[11px] text-fog-400 hover:border-neon-cyan-dim hover:text-neon-cyan">[ COPY TSV ]</button>'
                : ''
            }
          </div>
        </div>

        <div id="glass-box-body" class="min-h-[16rem]">
          ${this.renderBody()}
        </div>
      </div>
    `

    this.container.querySelectorAll<HTMLButtonElement>('[data-glass-tab]').forEach(btn => {
      btn.addEventListener('click', () => {
        const nextTab = btn.dataset.glassTab as GlassBoxTab | undefined
        if (nextTab) {
          this.setTab(nextTab)
        }
      })
    })

    const copyBtn = this.container.querySelector<HTMLButtonElement>('#glass-copy-tsv')
    if (copyBtn) {
      copyBtn.addEventListener('click', () => {
        this.copyLastQueryAsTsv(copyBtn)
      })
    }
  }

  private computeRowSummary(snap: ExecutionSnapshot | null): string | undefined {
    if (!snap) return undefined
    if (snap.error) return 'ERR'
    const queryOutputs = snap.outputs.filter(o => o.kind === 'query')
    if (queryOutputs.length > 0) {
      const last = queryOutputs[queryOutputs.length - 1]
      return `${last.row_count} ${last.row_count === 1 ? 'ROW' : 'ROWS'}`
    }
    const totalAffected = snap.outputs.reduce((acc, o) => acc + o.rows_affected, 0)
    return `${totalAffected} AFFECTED`
  }

  private renderBody(): string {
    const snap = this.snapshot
    if (!snap) {
      return `
        <div class="rounded border border-night-700 bg-night-950 p-6 font-mono text-xs text-fog-400">
          Initializing Rust → WebAssembly SQL:1999 engine...
        </div>
      `
    }

    if (snap.error && this.activeTab === 'result') {
      return `
        <div class="rounded border border-neon-red/70 bg-neon-red/10 p-4 font-mono text-xs text-neon-red whitespace-pre-wrap" role="alert">ERROR: ${escapeHtml(snap.error)}</div>
      `
    }

    switch (this.activeTab) {
      case 'result':
        return this.renderResultTab(snap)
      case 'plan':
        return this.renderPlanTab(snap.explain)
      case 'bytecode':
        return this.renderBytecodeTab(snap.explain)
    }
  }

  private renderResultTab(snap: ExecutionSnapshot): string {
    if (snap.outputs.length === 0) {
      return `
        <div class="rounded border border-night-700 bg-night-950 p-4 font-mono text-xs text-fog-400">
          No SQL statements executed.
        </div>
      `
    }

    return `<div class="space-y-4">${snap.outputs
      .map((out, idx) => this.renderStatementOutput(out, idx, snap.outputs.length))
      .join('')}</div>`
  }

  private renderStatementOutput(out: StatementOutput, idx: number, total: number): string {
    const stepPrefix = total > 1 ? `<span class="text-fog-400">#${idx + 1}</span> ` : ''

    if (out.kind === 'execute') {
      const msg = out.message || 'Statement executed'
      return `
        <div class="rounded border border-night-700 bg-night-950 px-3.5 py-2.5 font-mono text-xs flex flex-wrap items-center justify-between gap-2">
          <div class="text-fog-200">${stepPrefix}<span class="text-neon-cyan">[OK]</span> ${escapeHtml(msg)}</div>
          <div class="text-fog-400">${out.rows_affected} ${out.rows_affected === 1 ? 'row' : 'rows'} affected</div>
        </div>
      `
    }

    const banner = out.message
      ? `<div class="px-3 py-1.5 bg-night-900 border-b border-night-700 font-mono text-xs text-neon-cyan">${stepPrefix}${escapeHtml(out.message)}</div>`
      : ''

    if (out.rows.length === 0) {
      return `
        <div class="rounded border border-night-700 bg-night-950 overflow-hidden">
          ${banner}
          <div class="px-3.5 py-3 font-mono text-xs text-fog-400">
            ${stepPrefix}(0 rows) · columns: ${out.columns.map(escapeHtml).join(', ') || 'none'}
          </div>
        </div>
      `
    }

    const slicedRows = out.rows.slice(0, MAX_RENDERED_ROWS)
    const truncatedNotice =
      out.rows.length > MAX_RENDERED_ROWS
        ? `<div class="px-3 py-1.5 border-t border-night-700 bg-night-900 font-mono text-[11px] text-neon-orange">Showing first ${MAX_RENDERED_ROWS} of ${out.rows.length} rows. Add LIMIT to narrow output.</div>`
        : ''

    const headerHtml = out.columns.map(col => `<th>${escapeHtml(col)}</th>`).join('')
    const rowsHtml = slicedRows
      .map(rowStr => {
        const cells = parseRowJson(rowStr)
        const cellsHtml = out.columns
          .map((_, colIdx) => {
            const val = cells[colIdx]
            if (val === null || val === undefined) {
              return `<td class="text-fog-400 italic">NULL</td>`
            }
            if (typeof val === 'number') {
              return `<td class="text-neon-orange/95 tabular-nums">${escapeHtml(String(val))}</td>`
            }
            if (typeof val === 'boolean') {
              return `<td class="text-neon-cyan">${val ? 'TRUE' : 'FALSE'}</td>`
            }
            return `<td>${escapeHtml(String(val))}</td>`
          })
          .join('')
        return `<tr>${cellsHtml}</tr>`
      })
      .join('')

    return `
      <div class="rounded border border-night-700 bg-night-950 overflow-hidden">
        ${banner}
        <div class="overflow-x-auto max-h-[26rem] overflow-y-auto">
          <table class="results-table">
            <thead class="sticky top-0 z-10">
              <tr>${headerHtml}</tr>
            </thead>
            <tbody>${rowsHtml}</tbody>
          </table>
        </div>
        ${truncatedNotice}
      </div>
    `
  }

  private renderPlanTab(explain: ExplainOutput | null): string {
    if (!explain || !explain.supported) {
      return `
        <div class="rounded border border-night-700 bg-night-950 p-4 font-mono text-xs text-fog-400">
          ${escapeHtml(explain?.message || 'Run a SELECT, WITH, INSERT, UPDATE, or DELETE query to inspect its execution plan.')}
        </div>
      `
    }

    const eqpHtml = explain.eqp
      .trimEnd()
      .split('\n')
      .map(highlightEqpLine)
      .join('\n')

    const cteHtml =
      explain.cte_plans.length > 0
        ? `
          <div class="rounded border border-night-700 bg-night-950 p-4 space-y-3">
            <div class="flex items-center justify-between">
              <span class="font-mono text-[11px] uppercase tracking-wider text-neon-orange">WITH CTE SUB-PLANS (${explain.cte_plans.length})</span>
              <span class="font-mono text-[11px] text-fog-400">ExplainExecutor :: CTE Decomposition</span>
            </div>
            <div class="space-y-3">
              ${explain.cte_plans
                .map(
                  cte => `
                    <div class="border-t border-night-700 pt-2.5 first:border-t-0 first:pt-0">
                      <div class="mb-1.5 flex items-center gap-2 font-mono text-xs">
                        <span class="text-white font-semibold">${escapeHtml(cte.name)}</span>
                        ${
                          cte.recursive
                            ? '<span class="rounded-full border border-neon-orange-dim/60 px-2 py-0.5 text-[10px] text-neon-orange">RECURSIVE</span>'
                            : '<span class="rounded-full border border-neon-cyan-dim/60 px-2 py-0.5 text-[10px] text-neon-cyan">CTE</span>'
                        }
                      </div>
                      <pre class="font-mono text-xs leading-relaxed text-fog-200 overflow-x-auto">${cte.eqp
                        .trimEnd()
                        .split('\n')
                        .map(highlightEqpLine)
                        .join('\n')}</pre>
                    </div>
                  `
                )
                .join('')}
            </div>
          </div>
        `
        : ''

    return `
      <div class="space-y-3">
        <div class="rounded border border-night-700 bg-night-950 p-4">
          <div class="mb-2 flex flex-wrap items-center justify-between gap-2">
            <span class="font-mono text-[11px] uppercase tracking-wider text-neon-cyan">SQLITE EXPLAIN QUERY PLAN (EQP)</span>
            <span class="font-mono text-[11px] text-fog-400">crates/vibesql-executor/src/explain.rs</span>
          </div>
          <pre class="font-mono text-xs leading-relaxed text-fog-200 overflow-x-auto">${eqpHtml}</pre>
        </div>

        ${cteHtml}

        <div class="rounded border border-night-700 bg-night-950 p-4">
          <div class="mb-2 flex flex-wrap items-center justify-between gap-2">
            <span class="font-mono text-[11px] uppercase tracking-wider text-fog-400">PHYSICAL OPERATOR TREE</span>
            <span class="font-mono text-[11px] text-fog-400">ExplainResult::to_text()</span>
          </div>
          <pre class="font-mono text-xs leading-relaxed text-fog-200 overflow-x-auto">${escapeHtml(explain.plan_tree.trimEnd())}</pre>
        </div>
      </div>
    `
  }

  private renderBytecodeTab(explain: ExplainOutput | null): string {
    if (!explain || !explain.supported || explain.bytecode.length === 0) {
      return `
        <div class="rounded border border-night-700 bg-night-950 p-4 font-mono text-xs text-fog-400">
          ${escapeHtml(explain?.message || 'Run a query to inspect its VDBE-style virtual machine bytecode.')}
        </div>
      `
    }

    const rowsHtml = explain.bytecode
      .map(
        inst => `
          <tr>
            <td class="text-fog-400 tabular-nums">${inst.addr}</td>
            <td class="${opcodeBadgeClass(inst.opcode)}">${escapeHtml(inst.opcode)}</td>
            <td class="tabular-nums">${inst.p1}</td>
            <td class="tabular-nums">${inst.p2}</td>
            <td class="tabular-nums">${inst.p3}</td>
            <td class="text-neon-cyan">${escapeHtml(inst.p4)}</td>
            <td class="tabular-nums text-fog-400">${inst.p5}</td>
            <td class="text-fog-400">${escapeHtml(inst.comment)}</td>
          </tr>
        `
      )
      .join('')

    return `
      <div class="rounded border border-night-700 bg-night-950 overflow-hidden">
        <div class="px-4 py-2 bg-night-900 border-b border-night-700 flex flex-wrap items-center justify-between gap-2 font-mono text-[11px]">
          <span class="text-neon-orange uppercase tracking-wider">VDBE VIRTUAL MACHINE PROGRAM (${explain.bytecode.length} INSTRUCTIONS)</span>
          <span class="text-fog-400">ExplainResult::to_sqlite_vm()</span>
        </div>
        <div class="overflow-x-auto max-h-[26rem] overflow-y-auto">
          <table class="results-table">
            <thead class="sticky top-0 z-10">
              <tr>
                <th>addr</th>
                <th>opcode</th>
                <th>p1</th>
                <th>p2</th>
                <th>p3</th>
                <th>p4</th>
                <th>p5</th>
                <th>comment</th>
              </tr>
            </thead>
            <tbody>${rowsHtml}</tbody>
          </table>
        </div>
      </div>
    `
  }

  private copyLastQueryAsTsv(btn: HTMLButtonElement): void {
    const snap = this.snapshot
    if (!snap) return
    const queryOutputs = snap.outputs.filter(o => o.kind === 'query' && o.columns.length > 0)
    if (queryOutputs.length === 0) return
    const last = queryOutputs[queryOutputs.length - 1]

    const lines: string[] = [last.columns.join('\t')]
    for (const rowStr of last.rows) {
      const cells = parseRowJson(rowStr)
      lines.push(cells.map(v => (v === null || v === undefined ? 'NULL' : String(v))).join('\t'))
    }

    if (navigator.clipboard) {
      void navigator.clipboard.writeText(lines.join('\n')).then(() => {
        const original = btn.textContent
        btn.textContent = '[ COPIED ]'
        setTimeout(() => {
          btn.textContent = original
        }, 1200)
      })
    }
  }
}
