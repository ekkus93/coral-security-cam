import type { Hours, Schedule } from './api'

const NAMES = ['Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday', 'Sunday']
const text = (m: number) => `${String(Math.floor(m / 60)).padStart(2, '0')}:${String(m % 60).padStart(2, '0')}`

export function ScheduleSettings({ schedule, change }: { schedule: Schedule; change: (s: Schedule) => void }) {
  const setDay = (i: number, d: Partial<Hours>) =>
    change({ ...schedule, days: schedule.days.map((old, j) => (i === j ? { ...old, ...d } : old)) })
  const time = (i: number, key: 'from' | 'to', label: string) => (
    <input type="time" required aria-label={`${NAMES[i]}, ${label}`} value={text(schedule.days[i]![key])}
      onChange={e => {
        const [h, m] = e.target.value.split(':').map(Number)
        // an incomplete time comes as an empty text
        if (h !== undefined && m !== undefined) setDay(i, { [key]: h * 60 + m })
      }} />
  )
  return (
    <>
      <label className="row">Only at certain hours
        <input type="checkbox" checked={schedule.enabled} onChange={e => change({ ...schedule, enabled: e.target.checked })} />
      </label>
      {schedule.enabled && (
        <fieldset className="hours" aria-label="Recording hours">
          {schedule.days.map((d, i) => (
            <div key={i}>
              <label><input type="checkbox" checked={d.on} onChange={e => setDay(i, { on: e.target.checked })} />{NAMES[i]}</label>
              {d.on ? <>
                {time(i, 'from', 'start')} to {time(i, 'to', 'end')}
                {d.to === d.from ? <span className="quiet">24 hours</span> : d.to < d.from && <span className="quiet">next day</span>}
              </> : <span className="quiet">Not recorded</span>}
            </div>
          ))}
          <div><button type="button" onClick={() => change({ ...schedule, days: schedule.days.map(() => ({ ...schedule.days[0]! })) })}>Copy Monday to every day</button></div>
          <p className="quiet">Outside these hours the live view and room status still work, but nothing is recorded or emailed.</p>
        </fieldset>
      )}
    </>
  )
}
