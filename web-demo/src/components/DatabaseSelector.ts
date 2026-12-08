import { Component } from './base'
import { t, onI18nChange } from '../i18n'

export interface DatabaseOption {
  id: string
  name: string
  description: string
}

interface DatabaseSelectorState {
  databases: DatabaseOption[]
  selected: string
}

/**
 * Nocturnal database schema selector
 */
export class DatabaseSelectorComponent extends Component<DatabaseSelectorState> {
  private onChangeCallback: ((dbId: string) => void) | null = null

  constructor(databases: DatabaseOption[], selectedId: string = databases[0]?.id || '') {
    super('#database-selector', {
      databases,
      selected: selectedId,
    })

    onI18nChange(() => this.render())
  }

  onChange(callback: (dbId: string) => void): void {
    this.onChangeCallback = callback
  }

  getSelected(): string {
    return this.state.selected
  }

  setSelected(dbId: string, notify: boolean = true): void {
    if (this.state.databases.some(db => db.id === dbId)) {
      this.setState({ selected: dbId })
      if (notify && this.onChangeCallback) {
        this.onChangeCallback(dbId)
      }
    }
  }

  protected render(): void {
    const { databases, selected } = this.state

    if (databases.length === 0) {
      this.element.innerHTML = `<p class="font-mono text-xs text-fog-400">${this.escapeHtml(t('error-no-databases'))}</p>`
      return
    }

    const selectedDb = databases.find(db => db.id === selected)

    this.element.innerHTML = `
      <div class="inline-flex items-center gap-1.5 font-mono text-xs">
        <label for="db-select" class="text-fog-400 uppercase tracking-wider text-[11px]">SCHEMA:</label>
        <div class="relative">
          <select
            id="db-select"
            class="appearance-none bg-night-950 border border-night-700 hover:border-neon-cyan-dim rounded px-2.5 py-1 pr-7 font-mono text-xs text-fog-200 focus:outline-none focus:border-neon-cyan cursor-pointer"
            aria-label="Select database"
            title="${selectedDb ? this.escapeHtml(selectedDb.description) : 'Select database'}"
          >
            ${databases
              .map(
                db => `
              <option value="${this.escapeHtml(db.id)}" ${db.id === selected ? 'selected' : ''}>
                ${this.escapeHtml(db.name)}
              </option>
            `
              )
              .join('')}
          </select>
          <div class="pointer-events-none absolute inset-y-0 right-0 flex items-center px-2 text-fog-400">
            <svg class="fill-current h-3 w-3" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
              <path d="M5.293 7.293a1 1 0 011.414 0L10 10.586l3.293-3.293a1 1 0 111.414 1.414l-4 4a1 1 0 01-1.414 0l-4-4a1 1 0 010-1.414z"/>
            </svg>
          </div>
        </div>
      </div>
    `

    const select = this.element.querySelector('#db-select') as HTMLSelectElement | null
    if (select) {
      select.addEventListener('change', e => {
        const newValue = (e.target as HTMLSelectElement).value
        this.setSelected(newValue)
      })
    }
  }
}
