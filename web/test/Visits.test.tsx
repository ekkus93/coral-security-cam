import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { api, clock, onLoggedOut, type Visit } from '../src/api'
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
const paths = () => requests.map(r => r.path)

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

describe('a request from before a new login that is refused late', () => {
  let loggedOut: ReturnType<typeof vi.fn<() => void>>
  beforeEach(() => { loggedOut = vi.fn(); onLoggedOut(loggedOut) })
  const logIn = () => then(() => {
    api('POST', 'login', {})
    requests.at(-1)!.reply(undefined, 204)
  })
  const refuse = (r: Request) => then(() => r.reply({ error: 'Please log in' }, 401))

  test('leaves the new session and its list alone', async () => {
    const view = render(<Visits refresh={1} />)
    const a = requests[0]!
    await logIn()
    view.rerender(<Visits refresh={2} />)
    await then(() => requests.at(-1)!.reply([second]))
    await refuse(a)
    expect(loggedOut).not.toHaveBeenCalled()
    expect(shown()).toEqual([17])
    expect(error()).toBe('')
  })

  test('while it is still the latest, shows no error and asks again at once', async () => {
    render(<Visits />)
    await logIn()
    await refuse(requests[0]!)
    expect(loggedOut).not.toHaveBeenCalled()
    expect(error()).toBe('')
    expect(paths().slice(2)).toEqual(['/api/visits'])
    await then(() => requests.at(-1)!.reply([first]))
    expect(shown()).toEqual([911])
  })

  test('does nothing after its page was left', async () => {
    const old = render(<Visits />)
    const a = requests[0]!
    old.unmount()
    await logIn()
    render(<Visits />)
    await then(() => requests.at(-1)!.reply([second]))
    await refuse(a)
    expect(loggedOut).not.toHaveBeenCalled()
    expect(shown()).toEqual([17])
    expect(error()).toBe('')
  })

  test('one of the current session still ends it, once for several', async () => {
    await logIn()
    const view = render(<Visits refresh={1} />)
    view.rerender(<Visits refresh={2} />)
    const [a, b] = requests.slice(-2)
    await refuse(b!)
    await refuse(a!)
    expect(loggedOut).not.toHaveBeenCalled()
    await refuse(requests.at(-1)!)
    expect(loggedOut).toHaveBeenCalledTimes(1)
    expect(error()).toBe('')
    // nothing more is asked
    expect(paths().slice(3)).toEqual(['/api/session'])
  })

  test('a refusal that follows an unanswered question gets a question of its own', async () => {
    const view = render(<Visits refresh={1} />)
    await refuse(requests[0]!)
    const older = requests.at(-1)!
    view.rerender(<Visits refresh={2} />)
    await refuse(requests.at(-1)!)
    expect(paths().filter(p => p === '/api/session')).toHaveLength(2)
    const newer = requests.at(-1)!
    // says nothing about the refusal that came after it was asked
    await then(() => older.reply({ user: 'someone' }))
    await refuse(newer)
    expect(loggedOut).toHaveBeenCalledTimes(1)
  })

  test('a wrong password is not the end of a session', async () => {
    await then(() => {
      api('POST', 'login', {}).catch(() => {})
      requests.at(-1)!.reply({ error: 'Wrong user name or password' }, 401)
    })
    expect(loggedOut).not.toHaveBeenCalled()
  })

  test('a password change keeps the session, so an earlier refusal still ends it', async () => {
    render(<Visits />)
    await then(() => {
      api('PUT', 'password', {})
      requests.at(-1)!.reply(undefined, 204)
    })
    await refuse(requests[0]!)
    await refuse(requests.at(-1)!)
    expect(loggedOut).toHaveBeenCalledTimes(1)
  })
})

describe('a refusal while another tab may have logged in again', () => {
  let loggedOut: ReturnType<typeof vi.fn<() => void>>
  beforeEach(() => { loggedOut = vi.fn(); onLoggedOut(loggedOut) })
  const refuse = (r: Request) => then(() => r.reply({ error: 'Please log in' }, 401))
  const holds = () => then(() => requests.at(-1)!.reply({ user: 'someone' }))
  const tryAgain = "That didn't go through. Please try again."

  test('asks for the session, and if it holds, asks for the list again', async () => {
    render(<Visits />)
    await refuse(requests[0]!)
    expect(paths()).toEqual(['/api/visits', '/api/session'])
    await holds()
    expect(paths()).toEqual(['/api/visits', '/api/session', '/api/visits'])
    await then(() => requests[2]!.reply([first]))
    expect(loggedOut).not.toHaveBeenCalled()
    expect(shown()).toEqual([911])
    expect(error()).toBe('')
  })

  test('refused again, waits for the timer and says so; a success starts over', async () => {
    render(<Visits />)
    await refuse(requests[0]!)
    await holds()
    await refuse(requests[2]!)
    await holds()
    expect(requests).toHaveLength(4)
    expect(error()).toBe(tryAgain)
    await wait(10)
    expect(requests).toHaveLength(5)
    await then(() => requests[4]!.reply([first]))
    expect(error()).toBe('')
    await wait(10)
    await refuse(requests[5]!)
    await holds()
    expect(requests).toHaveLength(8)
  })

  test('several refusals share one question', async () => {
    const results = ['settings', 'email', 'setup'].map(path => api('GET', path).catch(e => e.message))
    for (const r of requests.slice(0, 3)) await refuse(r)
    expect(paths().slice(3)).toEqual(['/api/session'])
    await holds()
    expect(await Promise.all(results)).toEqual([tryAgain, tryAgain, tryAgain])
    // the next one asks anew
    api('GET', 'settings').catch(() => {})
    await refuse(requests[4]!)
    expect(paths().slice(5)).toEqual(['/api/session'])
    await holds()
  })

  test('several refusals share the end of the session', async () => {
    const results = ['settings', 'email'].map(path => api('GET', path).catch(e => e.message))
    for (const r of requests.slice(0, 2)) await refuse(r)
    await refuse(requests[2]!)
    expect(await Promise.all(results)).toEqual(['Please log in', 'Please log in'])
    expect(loggedOut).toHaveBeenCalledTimes(1)
    expect(requests).toHaveLength(3)
  })

  test.each([
    ['fails on the network', () => then(() => requests[1]!.fail())],
    ['gets no answer', () => wait(15)],
    ['meets a broken camera', () => then(() => requests[1]!.reply({ error: unreachable }, 500))],
  ])('stays logged in if the question %s, and the list is asked for again later', async (_, answer) => {
    render(<Visits />)
    await refuse(requests[0]!)
    await answer()
    expect(loggedOut).not.toHaveBeenCalled()
    expect(error()).toBe(unreachable)
    expect(requests).toHaveLength(2)
    await wait(10)
    expect(paths()[2]).toBe('/api/visits')
  })

  test('a question of an earlier session is not shared, and its answer changes nothing', async () => {
    api('GET', 'settings').catch(() => {})
    await refuse(requests[0]!)
    await then(() => { api('POST', 'login', {}); requests.at(-1)!.reply(undefined, 204) })
    api('GET', 'email').catch(() => {})
    await refuse(requests.at(-1)!)
    expect(paths().slice(3)).toEqual(['/api/email', '/api/session'])
    await refuse(requests[1]!)
    expect(loggedOut).not.toHaveBeenCalled()
    await refuse(requests[4]!)
    expect(loggedOut).toHaveBeenCalledTimes(1)
  })
})

describe('a visit that ended at time zero', () => {
  const zero: Visit = { id: 0, start: 0, end: 0, people: 1, clip_seconds: 30, saving: false, key: 0 }
  async function open(v: Visit) {
    render(<Visits />)
    await then(() => requests[0]!.reply([v]))
    const [row] = screen.getAllByRole('listitem')
    const text = row!.textContent
    await then(() => fireEvent.click(row!.querySelector('button')!))
    return { row: text, dialog: screen.getByRole('dialog').querySelector('p')!.textContent }
  }
  const deletable = () => screen.queryByRole('button', { name: 'Delete' }) !== null
  // nothing but the buttons, so no stray number
  const actions = () => screen.getByRole('dialog').querySelector('.actions')!.textContent

  test.each([
    ['with a clip', {}, '1 person, 0 s', '1 person, 0 s. Clip: 30 s', true, 'Download clipDelete'],
    ['with an empty clip', { clip_seconds: 0 }, '1 person, 0 s', '1 person, 0 s. Clip: 0 s', true, 'Download clipDelete'],
    ['with a picture only', { clip_seconds: null }, '1 person, 0 s', '1 person, 0 s. No clip.', true, 'Delete'],
    ['still being saved', { clip_seconds: null, saving: true }, '1 person, 0 s, saving the clip…', '1 person, 0 s. The clip is still being saved.', false, ''],
    ['still going on', { end: null, clip_seconds: null, saving: true }, '1 person, still here', '1 person, still here. If there is a clip, it appears after the visit.', false, ''],
  ])('%s', async (_, change, row, dialog, canDelete, buttons) => {
    const shownAs = await open({ ...zero, ...change })
    expect(shownAs).toEqual({ row: clock(0) + row, dialog })
    expect(deletable()).toBe(canDelete)
    expect(actions()).toBe(buttons)
  })

  test('shows the end of a visit that began before', async () => {
    const { row } = await open({ ...zero, start: -120_000 })
    expect(row).toBe(`${clock(-120_000)}–${clock(0)}1 person, 2 min`)
  })
})
