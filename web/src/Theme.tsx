import { useState } from 'react'
import { Icon } from './Icon'

const THEMES = ['auto', 'light', 'dark'] as const
type Theme = (typeof THEMES)[number]
const NAMES = { auto: 'Auto', light: 'Light', dark: 'Dark' }
const KEY = 'theme'

function stored(): Theme {
  try { return THEMES.find(t => t === localStorage.getItem(KEY)) ?? 'auto' } catch { return 'auto' } // storage can be blocked
}

/** All colors use light-dark(), which follows this property. */
const apply = (t: Theme) => { document.documentElement.style.colorScheme = t === 'auto' ? '' : t }
apply(stored())

/** Steps through automatic, light and dark. */
export function ThemeButton() {
  const [theme, setTheme] = useState(stored)
  return (
    <button type="button" className="destination" aria-label={`Color theme: ${NAMES[theme]}`} title="Change the color theme" onClick={() => {
      const t = THEMES[(THEMES.indexOf(theme) + 1) % THEMES.length]!
      setTheme(t); apply(t)
      try { localStorage.setItem(KEY, t) } catch { /* lasts until the page is closed */ }
    }}><span className="pill"><Icon name={theme} /></span>{NAMES[theme]}</button>
  )
}
