/**
 * Nocturnal Footer Component — 2AM Logic origin-proof exhibit attribution + build timestamp
 */

import { setBuildTimestamp } from '../utils/build-timestamp'

export class FooterComponent {
  constructor(showTimestamp: boolean = true) {
    if (showTimestamp) {
      if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', () => {
          setBuildTimestamp()
        })
      } else {
        setBuildTimestamp()
      }
    }
  }

  static render(showTimestamp: boolean = true): HTMLElement {
    const footer = document.createElement('footer')
    footer.className =
      'mx-auto max-w-7xl px-4 py-8 mt-12 border-t border-night-700 text-xs font-mono text-fog-400 flex flex-wrap items-center justify-between gap-4'

    const attribution = document.createElement('p')
    attribution.innerHTML =
      'An origin-proof exhibit from <a href="https://2amlogic.com" target="_blank" rel="noopener noreferrer" class="text-neon-orange hover:text-neon-cyan hover:underline">2AM Logic</a>'
    footer.appendChild(attribution)

    if (showTimestamp) {
      const timestamp = document.createElement('p')
      timestamp.id = 'build-timestamp'
      timestamp.className = 'text-xs text-fog-400'
      footer.appendChild(timestamp)
    }

    return footer
  }
}
