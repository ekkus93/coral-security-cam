import { useState } from 'react'

type Theme = 'auto' | 'light' | 'dark'
const KEY = 'theme'

function stored(): Theme {
  try {
    const t = localStorage.getItem(KEY)
    return t === 'light' || t === 'dark' ? t : 'auto'
  } catch { return 'auto' } // storage can be blocked
}

/** All colours use light-dark(), which follows this property. */
const apply = (t: Theme) => { document.documentElement.style.colorScheme = t === 'auto' ? '' : t }
apply(stored())

export function ThemeChoice() {
  const [theme, setTheme] = useState(stored)
  return (
    <select aria-label="Color theme" className="theme" value={theme} onChange={e => {
      const t = e.target.value as Theme
      setTheme(t); apply(t)
      try { localStorage.setItem(KEY, t) } catch { /* lasts until the page is closed */ }
    }}>
      <option value="auto">Auto</option>
      <option value="light">Light</option>
      <option value="dark">Dark</option>
    </select>
  )
}
