import './styles/main.css'
import { getStorageMode, isOpfsSupported, setLocale, getLocaleChangedMessage } from './db/wasm'
import { NavigationComponent } from './components/Navigation'
import { ExamplesComponent } from './components/Examples'
import type { ExampleSelectEvent } from './components/Examples'
import { DatabaseSelectorComponent } from './components/DatabaseSelector'
import type { DatabaseOption } from './components/DatabaseSelector'
import { sampleDatabases } from './data/sample-databases'
import { TORTURE_PRESETS, type TorturePreset } from './data/torture-presets'
import { initializeApp, setupThemeSync } from './app/initialization'
import { createExecutionHandler } from './app/query-executor'
import { initLocale, SUPPORTED_LOCALES } from './locale'
import { initI18n, setI18nLocale, updateDOM } from './i18n'
import { FooterComponent } from './components/Footer'

function renderPresetChips(
  container: HTMLElement | null,
  activePresetId: string,
  onSelectPreset: (preset: TorturePreset) => void
): void {
  if (!container) return

  container.innerHTML = TORTURE_PRESETS.map(preset => {
    const active = preset.id === activePresetId
    const cls = active ? 'preset-chip preset-chip--active' : 'preset-chip'
    return `
      <button
        type="button"
        data-preset-id="${preset.id}"
        class="hard-cut ${cls} flex items-center gap-2"
        title="${preset.badge}"
      >
        <span class="text-fog-400">${preset.code}</span>
        <span>${preset.label}</span>
      </button>
    `
  }).join('')

  container.querySelectorAll<HTMLButtonElement>('[data-preset-id]').forEach(btn => {
    btn.addEventListener('click', () => {
      const id = btn.dataset.presetId
      const found = TORTURE_PRESETS.find(p => p.id === id)
      if (found) {
        onSelectPreset(found)
      }
    })
  })
}

async function bootstrap(): Promise<void> {
  const locale = initLocale()
  initI18n(locale.current)

  // Render nav + footer immediately at t=0ms before WASM finishes downloading
  new NavigationComponent('home', undefined, locale)
  new FooterComponent(true)

  const presetContainer = document.getElementById('preset-strip')
  let activePresetId = TORTURE_PRESETS[0].id
  let onPresetSelected: (preset: TorturePreset) => void = () => {}

  renderPresetChips(presetContainer, activePresetId, preset => {
    onPresetSelected(preset)
  })

  try {
    const app = await initializeApp()
    updateDOM()

    locale.onChange(localeCode => {
      setLocale(localeCode)
      setI18nLocale(localeCode)
      updateDOM()
      document.documentElement.lang = localeCode

      const localeInfo = SUPPORTED_LOCALES.find(l => l.code === localeCode)
      if (localeInfo) {
        const message = getLocaleChangedMessage(localeInfo)
        if (message) {
          showLocaleToast(message)
        }
      }
    })

    setLocale(locale.current)
    setupThemeSync(app.theme, mode => app.editor.applyTheme(mode))

    // Update storage & engine telemetry pills
    const storageMode = getStorageMode()
    const opfsActive = isOpfsSupported() && storageMode.includes('OPFS')

    const storageStatusEl = document.getElementById('storage-status')
    if (storageStatusEl) {
      storageStatusEl.textContent = opfsActive ? 'OPFS' : 'MEMORY'
      storageStatusEl.className = opfsActive
        ? 'font-mono text-[11px] rounded border border-neon-cyan-dim/60 px-2 py-0.5 text-neon-cyan'
        : 'font-mono text-[11px] rounded border border-night-700 px-2 py-0.5 text-fog-400'
      storageStatusEl.title = opfsActive
        ? 'Origin Private File System persistent storage active'
        : 'In-memory session storage'
    }

    const engineStatusEl = document.getElementById('engine-status')
    if (engineStatusEl) {
      if (app.database.getDatabase()) {
        engineStatusEl.textContent = `WASM READY · ${Math.round(app.wasmLoadMs)}ms`
        engineStatusEl.className =
          'inline-flex items-center gap-1.5 rounded-full border border-neon-cyan-dim/60 px-2.5 py-0.5 font-mono text-xs text-neon-cyan'
      } else {
        engineStatusEl.textContent = 'WASM UNAVAILABLE'
        engineStatusEl.className =
          'inline-flex items-center gap-1.5 rounded-full border border-neon-red/60 px-2.5 py-0.5 font-mono text-xs text-neon-red'
      }
    }

    // Seed initial Employees hierarchy database & execute default torture query immediately (<2s)
    await app.database.loadDatabase(TORTURE_PRESETS[0].database)

    const executeHandler = createExecutionHandler(
      () => app.editor.getEditor(),
      () => app.database.getDatabase(),
      app.inspector,
      () => app.database.refreshTables()
    )

    app.editor.setExecuteShortcut(executeHandler)
    executeHandler()

    // Initialize Database Selector
    const databases: DatabaseOption[] = sampleDatabases.map(db => ({
      id: db.id,
      name: db.name,
      description: db.description,
    }))
    const databaseSelector = new DatabaseSelectorComponent(
      databases,
      app.database.getCurrentDatabaseId()
    )
    databaseSelector.onChange((dbId: string) => {
      void app.database.loadDatabase(dbId)
    })

    // Wire Torture Presets (1-click load + schema switch + execute)
    onPresetSelected = (preset: TorturePreset): void => {
      activePresetId = preset.id
      renderPresetChips(presetContainer, activePresetId, onPresetSelected)
      app.editor.getEditor().setValue(preset.sql)
      void (async (): Promise<void> => {
        if (preset.database !== app.database.getCurrentDatabaseId()) {
          await app.database.loadDatabase(preset.database)
          databaseSelector.setSelected(preset.database, false)
        }
        executeHandler()
      })()
    }
    renderPresetChips(presetContainer, activePresetId, onPresetSelected)

    // Wire 147+ SQL:1999 Corpus Examples sidebar
    const examplesComponent = new ExamplesComponent()
    examplesComponent.onSelect((event: ExampleSelectEvent) => {
      activePresetId = ''
      renderPresetChips(presetContainer, activePresetId, onPresetSelected)
      app.editor.getEditor().setValue(event.sql)
      void (async (): Promise<void> => {
        if (event.database !== app.database.getCurrentDatabaseId()) {
          await app.database.loadDatabase(event.database)
          databaseSelector.setSelected(event.database, false)
        }
        executeHandler()
      })()
    })

    app.layout.runButton?.addEventListener('click', () => {
      executeHandler()
    })

    // Upgrade to nocturnal Monaco editor seamlessly in place
    await app.editor.upgradeToMonaco(
      () => app.database.getTableNames(),
      () => executeHandler()
    )
  } catch (error) {
    console.error('Console bootstrap error:', error)
    const engineStatusEl = document.getElementById('engine-status')
    if (engineStatusEl) {
      engineStatusEl.textContent = 'BOOT ERROR'
      engineStatusEl.className =
        'inline-flex items-center gap-1.5 rounded-full border border-neon-red/60 px-2.5 py-0.5 font-mono text-xs text-neon-red'
    }
  }
}

function showLocaleToast(message: string): void {
  const existingToast = document.getElementById('locale-toast')
  if (existingToast) {
    existingToast.remove()
  }

  const toast = document.createElement('div')
  toast.id = 'locale-toast'
  toast.className =
    'fixed bottom-4 right-4 rounded border border-neon-cyan-dim bg-night-800 px-3.5 py-2 font-mono text-xs text-neon-cyan shadow-2xl z-50'
  toast.textContent = message
  document.body.appendChild(toast)

  setTimeout(() => {
    toast.remove()
  }, 2500)
}

document.addEventListener('DOMContentLoaded', () => void bootstrap())
