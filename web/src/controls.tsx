import { useEffect, useRef, type CSSProperties, type ReactNode } from 'react'

/**
 * A disabled control loses the focus. Call what this returns before setting
 * `busy`, to get the focus back afterwards.
 */
export function useKeptFocus(busy: boolean) {
  const focused = useRef<HTMLElement>(null)
  useEffect(() => {
    // not if it has been moved somewhere else meanwhile
    if (!busy && document.activeElement === document.body) focused.current?.focus({ preventScroll: true })
  }, [busy])
  return () => { focused.current = document.activeElement as HTMLElement | null }
}

/** One line of a settings group: text on the left, a control on the right. */
export const Row = ({ label, help, children }: { label: string; help?: string; children: ReactNode }) => (
  <label className="row">
    <span className="text"><span>{label}</span>{help && <small>{help}</small>}</span>
    <span className="control">{children}</span>
  </label>
)

export const Switch = ({ checked, change }: { checked: boolean; change: (on: boolean) => void }) =>
  <input type="checkbox" role="switch" className="switch" checked={checked} onChange={e => change(e.target.checked)} />

// UTC is the camera's default, but browsers leave it out of their list
const ZONES = ['UTC', ...Intl.supportedValuesOf('timeZone').filter(z => z !== 'UTC')]

export const ZoneRow = ({ help, zone, change }: { help: string; zone: string; change: (zone: string) => void }) => (
  <Row label="Time zone" help={help}>
    <select value={zone} onChange={e => change(e.target.value)}>
      {(ZONES.includes(zone) ? ZONES : [zone, ...ZONES]).map(z => <option key={z}>{z}</option>)}
    </select>
  </Row>
)

/** Shown when settings were changed elsewhere while being edited here. */
export const Conflict = ({ names, mine, theirs }: { names: string; mine: () => void; theirs: () => void }) => (
  <div className="warning" role="alert">
    <p>Changed somewhere else while you were editing: {names}. Your changes are still here.</p>
    <div className="actions">
      <button type="button" onClick={mine}>Save mine anyway</button>
      <button type="button" onClick={theirs}>Use the newer values</button>
    </div>
  </div>
)

function Slider({ label, help, shown, value, min, max, step, change }: {
  label: string; help: string; shown: string; value: number; min: number; max: number; step: number; change: (v: number) => void
}) {
  return (
    <label className="row tall">
      <span className="text">
        <span className="split"><span>{label}</span><span className="shown">{shown}</span></span>
        <small>{help}</small>
      </span>
      <input type="range" min={min} max={max} step={step} value={value} onChange={e => change(e.target.valueAsNumber)}
        style={{ '--at': (value - min) / (max - min) } as CSSProperties} />
    </label>
  )
}

type Percent = { value: number; change: (v: number) => void }

export const Sureness = ({ value, change }: Percent) => (
  <Slider label="How sure to be that it's a person" help="Lower finds people further away. Higher gives fewer false alarms."
    shown={`${Math.round(value * 100)}%`} value={value} min={0.1} max={0.95} step={0.05} change={change} />
)

export const SmallestPerson = ({ value, change }: Percent) => (
  <Slider label="Smallest person" help="Ignores people who look less tall than this part of the picture because they are far away. The Watch page marks them as ignored."
    shown={value ? `${Math.round(value * 100)}%` : 'Any size'} value={value} min={0} max={0.8} step={0.05} change={change} />
)
