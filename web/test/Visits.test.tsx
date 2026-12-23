import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { clock, type Visit } from '../src/api'
import { Visits } from '../src/Visits'
import { server, type Request } from './server'

const at = (time: string) => Date.parse(`2026-05-04T${time}Z`)
const visit = (id: number, time: string): Visit =>
  ({ id, start: at(time), end: at(time) + 120_000, people: 1, clip_seconds: 30, saving: false, key: 0 })
// random ids: their order says nothing about time
const first = visit(911, '09:00:00'), second = visit(17, '11:00:00')
const unreachable = "Can't reach the camera"

let requests: Request[]
beforeEach(() => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval', 'Date'] })
  vi.setSystemTime(at('12:00:00'))
  // the real one has a timer of its own, which the fake clock can't move
  vi.spyOn(AbortSignal, 'timeout').mockImplementation(ms => {
    const c = new AbortController()
    setTimeout(() => c.abort(), ms)
    return c.signal
  })
  // jsdom has the element but can't open or close it
  HTMLDialogElement.prototype.showModal = function () { this.open = true }
  HTMLDialogElement.prototype.close = function () { this.open = false; this.dispatchEvent(new Event('close')) }
  requests = server()
})
afterEach(() => { cleanup(); vi.useRealTimers(); vi.restoreAllMocks(); vi.unstubAllGlobals() })

/** Does something and lets everything that follows from it happen. */
const then = (f: () => void) => act(async () => f())
const wait = (seconds: number) => act(() => vi.advanceTimersByTimeAsync(seconds * 1000))
const click = (name: string) => then(() => fireEvent.click(screen.getByRole('button', { name })))
const shown = () => [...document.querySelectorAll('li img')].map(i => Number(i.getAttribute('src')!.split('/')[3]))
const error = () => document.querySelector('section > .error')!.textContent

test('times come from the start of a visit, in the order the camera sends', async () => {
  render(<Visits />)
  await then(() => requests[0]!.reply([second, first]))
  expect(shown()).toEqual([17, 911])
  expect(screen.getAllByRole('heading', { level: 3 }).map(h => h.textContent)).toEqual(['Today'])
  const [row] = screen.getAllByRole('listitem')
  expect(row!.textContent).toBe(`${clock(second.start)}–${clock(second.end!)}1 person, 2 min`)

  await then(() => fireEvent.click(row!.querySelector('button')!))
  const dialog = screen.getByRole('dialog', { name: `Today, ${clock(second.start)}` })
  expect(dialog.textContent).toContain('1 person, 2 min. Clip: 30 s')
  const download = screen.getByRole('link', { name: 'Download clip' })
  expect(download.getAttribute('download')).toBe('visit-2026-05-04T11-00-00.mp4')
  expect(download.getAttribute('href')).toBe('/api/visits/17/clip.mp4')
})

describe.each(['succeeds', 'fails'])('an earlier request that %s', earlier => {
  const answerA = () => then(() => earlier === 'succeeds' ? requests[0]!.reply([first]) : requests[0]!.reply({ error: 'old' }, 500))

  describe.each(['succeeds', 'fails'])('and a later one that %s', later => {
    const answerB = () => then(() => later === 'succeeds' ? requests[1]!.reply([second]) : requests[1]!.reply({ error: 'new' }, 500))
    const expectB = () => {
      expect(shown()).toEqual(later === 'succeeds' ? [17] : [])
      expect(error()).toBe(later === 'succeeds' ? '' : 'new')
    }
    const issueBoth = () => {
      const view = render(<Visits refresh={1} />)
      view.rerender(<Visits refresh={2} />)
      expect(requests).toHaveLength(2)
    }

    test('is ignored while the later one waits', async () => {
      issueBoth()
      await answerA()
      expect(shown()).toEqual([])
      expect(error()).toBe('')
      await answerB()
      expectB()
    })

    test('is ignored after the later one', async () => {
      issueBoth()
      await answerB()
      await answerA()
      expectB()
    })
  })
})

test('the timer leaves a slow request alone, and its reply arrives', async () => {
  render(<Visits />)
  await wait(45)
  expect(requests).toHaveLength(1)
  await then(() => requests[0]!.reply([first]))
  expect(shown()).toEqual([911])
  await wait(10)
  expect(requests).toHaveLength(2)
})

test('a change on the camera asks at once, and the timer then waits for that request', async () => {
  const view = render(<Visits refresh={1} />)
  view.rerender(<Visits refresh={2} />)
  expect(requests).toHaveLength(2)
  // the old reply doesn't end the wait for the new one
  await then(() => requests[0]!.reply([first]))
  await wait(30)
  expect(requests).toHaveLength(2)
})

test('polling goes on after a failure', async () => {
  render(<Visits />)
  await then(() => requests[0]!.fail())
  expect(error()).toBe(unreachable)
  await wait(10)
  expect(requests).toHaveLength(2)
  await then(() => requests[1]!.reply([first]))
  expect(error()).toBe('')
  expect(shown()).toEqual([911])
})

test('a request that never settles is given up after a minute', async () => {
  render(<Visits />)
  await wait(59)
  expect(requests).toHaveLength(1)
  expect(error()).toBe('')
  await wait(1)
  expect(error()).toBe(unreachable)
  await wait(10)
  expect(requests).toHaveLength(2)
  await then(() => requests[1]!.reply([first]))
  expect(shown()).toEqual([911])
})

test.each(['succeeds', 'fails'])('a request from before a deletion that %s late is ignored', async outcome => {
  const view = render(<Visits refresh={1} />)
  await then(() => requests[0]!.reply([second, first]))
  view.rerender(<Visits refresh={2} />)
  const late = requests[1]!

  await then(() => fireEvent.click(screen.getAllByRole('listitem')[0]!.querySelector('button')!))
  await click('Delete')
  await click('Delete visit')
  const deletion = requests[2]!
  expect([deletion.method, deletion.path]).toEqual(['DELETE', '/api/visits/17'])
  await then(() => deletion.reply(undefined, 204))
  expect(screen.queryByRole('dialog')).toBeNull()
  expect(shown()).toEqual([911])
  // asked again at once
  expect(requests).toHaveLength(4)

  await then(() => outcome === 'succeeds' ? late.reply([second, first]) : late.reply({ error: 'old' }, 500))
  expect(shown()).toEqual([911])
  expect(error()).toBe('')
  await then(() => requests[3]!.reply([first]))
  expect(shown()).toEqual([911])
})

// React drops updates to an unmounted page by itself, so only the timer can be seen from here
test('leaving the page stops the polling', async () => {
  const view = render(<Visits />)
  view.unmount()
  await then(() => requests[0]!.reply([first]))
  await wait(120)
  expect(requests).toHaveLength(1)
})
