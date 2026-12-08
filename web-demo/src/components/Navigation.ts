import { Component } from './base'
import type { Theme } from '../theme'
import { LocaleSelectorComponent } from './LocaleSelector'
import type { Locale } from '../locale'
import { onI18nChange } from '../i18n'

export interface NavigationLink {
  id: string
  label: string
  href: string
  external?: boolean
}

interface NavigationState {
  currentPage: string
}

/**
 * Nocturnal instrument navigation bar (`vibesql.org` — 2AM Logic aesthetic).
 * Hides the stale 1-datapoint `trends.html` link and points GitHub to `2AMLogic/vibesql`.
 */
export class NavigationComponent extends Component<NavigationState> {
  private localeSystem: Locale | null = null

  constructor(currentPage: string, _themeSystem?: Theme, localeSystem?: Locale) {
    super('#nav-container', { currentPage })
    this.localeSystem = localeSystem || null

    onI18nChange(() => this.render())
  }

  protected render(): void {
    const { currentPage } = this.state
    const activeId = currentPage === 'terminal' ? 'home' : currentPage

    const links: NavigationLink[] = [
      {
        id: 'home',
        label: 'CONSOLE',
        href: './',
      },
      {
        id: 'conformance',
        label: 'CONFORMANCE',
        href: 'conformance.html',
      },
      {
        id: 'benchmarks',
        label: 'BENCHMARKS',
        href: 'benchmarks.html',
      },
      {
        id: 'crates',
        label: 'CRATES.IO',
        href: 'https://crates.io/crates/vibesql',
        external: true,
      },
      {
        id: 'github',
        label: 'GITHUB',
        href: 'https://github.com/2AMLogic/vibesql',
        external: true,
      },
    ]

    this.element.innerHTML = `
      <nav class="flex flex-wrap items-center gap-1.5" role="navigation" aria-label="Main navigation">
        ${links.map(link => this.renderNavLink(link, activeId)).join('')}
        <div class="w-px h-5 bg-night-700 mx-1 hidden sm:block" aria-hidden="true"></div>
        <div id="locale-selector-nav" class="flex items-center"></div>
      </nav>
    `

    setTimeout(() => {
      if (this.localeSystem) {
        const localeSelectorContainer = this.element.querySelector(
          '#locale-selector-nav'
        ) as HTMLDivElement | null
        if (localeSelectorContainer) {
          const wrapper = document.createElement('div')
          wrapper.id = 'locale-selector'
          localeSelectorContainer.appendChild(wrapper)
          new LocaleSelectorComponent(this.localeSystem)
        }
      }
    }, 0)
  }

  private renderNavLink(link: NavigationLink, activeId: string): string {
    const isActive = link.id === activeId
    const classes = isActive
      ? 'border-neon-orange bg-neon-orange/15 text-neon-orange'
      : 'border-night-700 bg-night-800/80 text-fog-400 hover:border-neon-cyan-dim hover:text-neon-cyan'

    return `
      <a
        href="${this.escapeHtml(link.href)}"
        ${link.external ? 'target="_blank" rel="noopener noreferrer"' : ''}
        class="hard-cut inline-flex items-center gap-1 rounded border px-2.5 py-1 font-mono text-xs tracking-wider ${classes}"
        aria-label="${this.escapeHtml(link.label)}"
        ${isActive ? 'aria-current="page"' : ''}
      >
        [${this.escapeHtml(link.label)}]${link.external ? '<span aria-hidden="true">↗</span>' : ''}
      </a>
    `
  }
}
