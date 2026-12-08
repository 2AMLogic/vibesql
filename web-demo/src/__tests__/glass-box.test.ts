import { describe, it, expect, beforeEach } from 'vitest'
import { initDatabase } from '../db/wasm'
import type { Database } from '../db/types'
import { getSampleDatabase, loadSampleDatabase } from '../data/sample-databases'
import { TORTURE_PRESETS } from '../data/torture-presets'
import { executeSqlWithGlassBox } from '../app/query-executor'
import { GlassBoxInspector } from '../components/GlassBoxInspector'

describe('Glass-Box SQL Dispatch, Torture Presets & ExplainExecutor X-Ray', () => {
  let db: Database

  beforeEach(async () => {
    db = await initDatabase(false)
  })

  it('executes every curated torture preset without errors and populates ExplainExecutor plans', () => {
    for (const preset of TORTURE_PRESETS) {
      const sample = getSampleDatabase(preset.database)
      expect(sample, `Missing sample database ${preset.database}`).toBeDefined()
      loadSampleDatabase(db, sample!)

      const snapshot = executeSqlWithGlassBox(db, preset.sql)
      expect(snapshot.error, `Preset ${preset.id} failed: ${snapshot.error}`).toBeNull()
      expect(snapshot.outputs.length).toBeGreaterThan(0)

      const queryOutputs = snapshot.outputs.filter(o => o.kind === 'query')
      expect(queryOutputs.length, `Preset ${preset.id} produced no query rows`).toBeGreaterThan(0)
      expect(queryOutputs[queryOutputs.length - 1].row_count).toBeGreaterThan(0)

      expect(snapshot.explain).not.toBeNull()
      expect(snapshot.explain?.supported).toBe(true)
      expect(snapshot.explain?.eqp).toContain('QUERY PLAN')
      expect(snapshot.explain?.bytecode.length).toBeGreaterThan(0)
    }
  })

  it('exposes index SEARCH in EQP and CTE sub-plans for multi-statement indexed CTE scripts', () => {
    const northwind = getSampleDatabase('northwind')!
    loadSampleDatabase(db, northwind)

    const indexedPreset = TORTURE_PRESETS.find(p => p.id === 'indexed-eqp')!
    const snapshot = executeSqlWithGlassBox(db, indexedPreset.sql)

    expect(snapshot.error).toBeNull()
    expect(snapshot.explain?.supported).toBe(true)
    expect(snapshot.explain?.eqp).toContain('idx_products_cat_price')
    expect(snapshot.explain?.cte_plans.length).toBe(1)
    expect(snapshot.explain?.cte_plans[0].name).toBe('category_rollup')
  })

  it('hard-cuts between [ RESULT ], [ QUERY PLAN / EQP ], and [ VM BYTECODE ] in GlassBoxInspector', () => {
    const employees = getSampleDatabase('employees')!
    loadSampleDatabase(db, employees)

    const container = document.createElement('div')
    const inspector = new GlassBoxInspector(container)
    const snapshot = executeSqlWithGlassBox(db, TORTURE_PRESETS[0].sql)
    inspector.update(snapshot)

    expect(inspector.getActiveTab()).toBe('result')
    expect(container.textContent).toContain('Sarah Chen')

    inspector.setTab('plan')
    expect(inspector.getActiveTab()).toBe('plan')
    expect(container.textContent).toContain('SQLITE EXPLAIN QUERY PLAN (EQP)')
    expect(container.textContent).toContain('org_tree')

    inspector.setTab('bytecode')
    expect(inspector.getActiveTab()).toBe('bytecode')
    expect(container.textContent).toContain('VDBE VIRTUAL MACHINE PROGRAM')
    expect(container.textContent).toContain('ResultRow')
  })
})
