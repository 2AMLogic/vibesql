import { Component } from './base'
import type { Locale, LocaleCode, LocaleInfo } from '../locale'
import { t, onI18nChange } from '../i18n'

interface LocaleSelectorState {
  currentLocale: LocaleCode
  supported: LocaleInfo[]
  isOpen: boolean
}

/**
 * Nocturnal monospace locale selector dropdown
 */
export class LocaleSelectorComponent extends Component<LocaleSelectorState> {
  private localeSystem: Locale
  private unsubscribeLocale: (() => void) | null = null
  private unsubscribeI18n: (() => void) | null = null
  private boundDocClick: (event: MouseEvent) => void

  constructor(localeSystem: Locale) {
    super('#locale-selector', {
      currentLocale: localeSystem.current,
      supported: localeSystem.supported,
      isOpen: false,
    })
    this.localeSystem = localeSystem
    this.boundDocClick = this.handleDocumentClick.bind(this)

    this.unsubscribeLocale = localeSystem.onChange(locale => {
      this.setState({ currentLocale: locale })
    })

    this.unsubscribeI18n = onI18nChange(() => {
      this.render()
    })

    document.addEventListener('click', this.boundDocClick)
  }

  destroy(): void {
    if (this.unsubscribeLocale) {
      this.unsubscribeLocale()
    }
    if (this.unsubscribeI18n) {
      this.unsubscribeI18n()
    }
    document.removeEventListener('click', this.boundDocClick)
  }

  private handleDocumentClick(event: MouseEvent): void {
    const target = event.target as HTMLElement
    if (!this.element.contains(target) && this.state.isOpen) {
      this.setState({ isOpen: false })
    }
  }

  private toggleDropdown(): void {
    this.setState({ isOpen: !this.state.isOpen })
  }

  private selectLocale(code: LocaleCode): void {
    this.localeSystem.setLocale(code)
    this.setState({ isOpen: false })
  }

  protected render(): void {
    const { currentLocale, supported, isOpen } = this.state
    const currentLocaleInfo = supported.find(l => l.code === currentLocale)
    const shortCode = currentLocale.split('-')[0].toUpperCase()

    this.element.innerHTML = `
      <div class="relative">
        <button
          id="locale-toggle-btn"
          type="button"
          class="hard-cut rounded border border-night-700 bg-night-800/80 px-2 py-1 font-mono text-xs text-fog-400 hover:border-neon-cyan-dim hover:text-neon-cyan"
          aria-label="${this.escapeHtml(t('locale-select'))}"
          aria-haspopup="listbox"
          aria-expanded="${isOpen}"
          title="${this.escapeHtml(currentLocaleInfo?.nativeName ?? currentLocale)}"
        >
          [${this.escapeHtml(shortCode)}]
        </button>
        <div
          id="locale-dropdown"
          class="${isOpen ? '' : 'hidden'} absolute right-0 mt-1.5 w-52 max-h-72 overflow-y-auto rounded border border-night-700 bg-night-800 py-1 shadow-2xl z-50"
          role="listbox"
          aria-label="Language selection"
        >
          ${supported
            .map(
              locale => `
            <button
              type="button"
              class="locale-option hard-cut w-full px-3 py-1.5 text-left flex items-center justify-between font-mono text-xs hover:bg-night-900 ${
                locale.code === currentLocale ? 'text-neon-cyan' : 'text-fog-200'
              }"
              data-locale="${locale.code}"
              role="option"
              aria-selected="${locale.code === currentLocale}"
            >
              <span>${this.escapeHtml(locale.nativeName)}</span>
              <span class="text-[10px] text-fog-400">${this.escapeHtml(locale.code)}</span>
            </button>
          `
            )
            .join('')}
        </div>
      </div>
    `

    const toggleBtn = this.element.querySelector('#locale-toggle-btn')
    if (toggleBtn) {
      toggleBtn.addEventListener('click', event => {
        event.stopPropagation()
        this.toggleDropdown()
      })
    }

    const options = this.element.querySelectorAll('.locale-option')
    options.forEach(option => {
      option.addEventListener('click', event => {
        event.stopPropagation()
        const localeCode = (event.currentTarget as HTMLElement).dataset.locale as LocaleCode
        this.selectLocale(localeCode)
      })
    })
  }
}
