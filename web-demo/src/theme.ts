/**
 * Nocturnal theme controller (2AM Logic aesthetic — night-950 ground, crisp neon tubes).
 *
 * Digital brand surfaces always sit on night-950 (`#0b0e13`); neon marks are never placed
 * on a light ground. Preserves the `Theme` interface for all page entry points.
 */

export interface Theme {
  /** Keeps nocturnal dark mode active */
  toggle(): boolean
  /** Current theme (always 'dark' on nocturnal surfaces) */
  readonly current: 'light' | 'dark'
}

export function initTheme(): Theme {
  if (typeof document !== 'undefined') {
    document.documentElement.classList.add('dark')
  }

  return {
    toggle(): boolean {
      if (typeof document !== 'undefined') {
        document.documentElement.classList.add('dark')
      }
      return true
    },

    get current(): 'light' | 'dark' {
      return 'dark'
    },
  }
}
