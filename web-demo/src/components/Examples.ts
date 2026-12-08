import { Component } from './base'
import { exampleCategories, type QueryExample } from '../data/examples'

interface ExamplesState {
  expandedCategories: Set<string>
  searchQuery: string
}

export interface ExampleSelectEvent {
  sql: string
  database: 'northwind' | 'employees' | 'company' | 'university' | 'empty' | 'sqllogictest'
}

/**
 * Nocturnal SQL:1999 Corpus Catalog (147+ queries across 24 categories).
 */
export class ExamplesComponent extends Component<ExamplesState> {
  private onSelectCallback: ((event: ExampleSelectEvent) => void) | null = null

  constructor() {
    super('#examples', {
      expandedCategories: new Set(['recursive', 'window']),
      searchQuery: '',
    })
  }

  onSelect(callback: (event: ExampleSelectEvent) => void): void {
    this.onSelectCallback = callback
  }

  toggleCategory(categoryId: string): void {
    const expanded = new Set(this.state.expandedCategories)
    if (expanded.has(categoryId)) {
      expanded.delete(categoryId)
    } else {
      expanded.add(categoryId)
    }
    this.setState({ expandedCategories: expanded })
  }

  private selectExample(example: QueryExample): void {
    // Strip legacy "-- ⏭️ SKIP: ..." trailing comment lines left over from week-1 stubs
    const cleanedSql = example.sql
      .split('\n')
      .filter(line => !line.trim().startsWith('-- ⏭️ SKIP:'))
      .join('\n')
      .trim()

    if (this.onSelectCallback) {
      this.onSelectCallback({
        sql: cleanedSql,
        database: example.database,
      })
    }
  }

  setSearchQuery(query: string): void {
    this.setState({ searchQuery: query.toLowerCase() })
  }

  private matchesFilters(example: QueryExample): boolean {
    const { searchQuery } = this.state
    if (!searchQuery) return true

    const matchesTitle = example.title.toLowerCase().includes(searchQuery)
    const matchesDescription = example.description.toLowerCase().includes(searchQuery)
    const matchesFeatures = example.sqlFeatures.some(f => f.toLowerCase().includes(searchQuery))
    const matchesTags = example.tags?.some(t => t.toLowerCase().includes(searchQuery)) || false

    return matchesTitle || matchesDescription || matchesFeatures || matchesTags
  }

  private getFilteredQueries(queries: QueryExample[]): QueryExample[] {
    return queries.filter(q => this.matchesFilters(q))
  }

  protected render(): void {
    const { expandedCategories, searchQuery } = this.state
    const filteredCount = exampleCategories.reduce(
      (sum, cat) => sum + this.getFilteredQueries(cat.queries).length,
      0
    )

    this.element.innerHTML = `
      <div class="instrument-panel overflow-hidden">
        <div class="px-4 py-3 border-b border-night-700">
          <div class="flex items-center justify-between gap-2">
            <h2 class="font-mono text-xs uppercase tracking-wider text-neon-cyan font-semibold">
              SQL:1999 CORPUS
            </h2>
            <span class="font-mono text-[11px] text-fog-400">
              ${filteredCount}/${this.getTotalExampleCount()}
            </span>
          </div>
          <div class="mt-2.5">
            <input
              type="text"
              id="example-search"
              placeholder="Filter 24 categories..."
              value="${this.escapeHtml(searchQuery)}"
              class="w-full rounded border border-night-700 bg-night-950 px-2.5 py-1.5 font-mono text-xs text-fog-200 placeholder-fog-400 focus:border-neon-cyan focus:outline-none"
            />
          </div>
        </div>

        <div class="divide-y divide-night-700 overflow-y-auto max-h-[42rem]">
          ${exampleCategories.map(category => this.renderCategory(category, expandedCategories)).join('')}
        </div>
      </div>
    `

    this.setupEventListeners()
  }

  private getTotalExampleCount(): number {
    return exampleCategories.reduce((sum, cat) => sum + cat.queries.length, 0)
  }

  private renderCategory(
    category: (typeof exampleCategories)[0],
    expandedCategories: Set<string>
  ): string {
    const isExpanded = expandedCategories.has(category.id) || Boolean(this.state.searchQuery)
    const filteredQueries = this.getFilteredQueries(category.queries)

    if (filteredQueries.length === 0) {
      return ''
    }

    return `
      <div class="category-section">
        <button
          type="button"
          class="category-toggle hard-cut w-full px-3.5 py-2.5 text-left hover:bg-night-900 flex justify-between items-center gap-2"
          data-category-id="${this.escapeHtml(category.id)}"
          aria-expanded="${isExpanded}"
        >
          <span class="font-mono text-xs text-fog-200 truncate">
            ${this.escapeHtml(category.title)}
          </span>
          <span class="font-mono text-[11px] text-fog-400 flex-shrink-0">
            ${filteredQueries.length} ${isExpanded ? '▾' : '▸'}
          </span>
        </button>

        ${
          isExpanded
            ? `
          <div class="bg-night-950/70 divide-y divide-night-700/60">
            ${filteredQueries.map(query => this.renderQuery(query)).join('')}
          </div>
        `
            : ''
        }
      </div>
    `
  }

  private renderQuery(query: QueryExample): string {
    return `
      <button
        type="button"
        class="example-item hard-cut w-full px-3.5 py-2.5 text-left hover:bg-night-800 group"
        data-example-id="${this.escapeHtml(query.id)}"
        aria-label="Load ${this.escapeHtml(query.title)} example"
      >
        <div class="flex items-start justify-between gap-2">
          <div class="font-mono text-xs text-fog-200 group-hover:text-neon-orange">
            ${this.escapeHtml(query.title)}
          </div>
          <span class="font-mono text-[10px] rounded border border-night-700 px-1.5 py-0.5 text-fog-400 flex-shrink-0">
            ${this.escapeHtml(query.database)}
          </span>
        </div>
        <div class="text-[11px] text-fog-400 mt-1 line-clamp-2">
          ${this.escapeHtml(query.description)}
        </div>
      </button>
    `
  }

  private setupEventListeners(): void {
    const searchInput = this.element.querySelector('#example-search') as HTMLInputElement | null
    if (searchInput) {
      searchInput.addEventListener('input', e => {
        const target = e.target as HTMLInputElement
        const cursor = target.selectionStart ?? target.value.length
        this.setSearchQuery(target.value)
        const refreshed = this.element.querySelector('#example-search') as HTMLInputElement | null
        if (refreshed) {
          refreshed.focus()
          refreshed.setSelectionRange(cursor, cursor)
        }
      })
    }

    this.element.querySelectorAll('.category-toggle').forEach(toggle => {
      toggle.addEventListener('click', () => {
        const categoryId = toggle.getAttribute('data-category-id')
        if (categoryId) {
          this.toggleCategory(categoryId)
        }
      })
    })

    this.element.querySelectorAll('.example-item').forEach(item => {
      item.addEventListener('click', () => {
        const exampleId = item.getAttribute('data-example-id')
        if (exampleId) {
          const example = this.findExampleById(exampleId)
          if (example) {
            this.selectExample(example)
          }
        }
      })
    })
  }

  private findExampleById(id: string): QueryExample | undefined {
    for (const category of exampleCategories) {
      const example = category.queries.find((q: QueryExample) => q.id === id)
      if (example) {
        return example
      }
    }
    return undefined
  }
}
