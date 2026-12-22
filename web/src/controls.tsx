import type { CSSProperties, ReactNode } from 'react'

/** One line of a settings group: text on the left, a control on the right. */
export const Row = ({ label, help, children }: { label: string; help?: string; children: ReactNode }) => (
  <label className="row">
    <span className="text"><span>{label}</span>{help && <small>{help}</small>}</span>
    <span className="control">{children}</span>
  </label>
)

export const Switch = ({ checked, change }: { checked: boolean; change: (on: boolean) => void }) =>
  <input type="checkbox" role="switch" className="switch" checked={checked} onChange={e => change(e.target.checked)} />

export function Sureness({ value, change }: { value: number; change: (v: number) => void }) {
  const [min, max] = [0.1, 0.95]
  return (
    <label className="row tall">
      <span className="text">
        <span className="split"><span>How sure to be that it's a person</span><output>{Math.round(value * 100)}%</output></span>
        <small>Lower finds people further away. Higher gives fewer false alarms.</small>
      </span>
      <input type="range" min={min} max={max} step={0.05} value={value} onChange={e => change(e.target.valueAsNumber)}
        style={{ '--at': (value - min) / (max - min) } as CSSProperties} />
    </label>
  )
}
