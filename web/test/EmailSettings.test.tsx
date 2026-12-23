import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { timezone, type Email } from '../src/api'
import { EmailSettings } from '../src/EmailSettings'
import { server, type Request } from './server'

// no password, and none is ever sent by the camera
const email: Email = {
  revision: 4, saved: true, has_password: false, waiting: 0, status: { last_sent: null, error: null },
  config: {
    enabled: false, from: 'camera@example.com', to: ['someone@example.com'], clip: false, more: false, covered: false, gap: 5,
    timezone: 'America/Los_Angeles',
  },
}

let requests: Request[]
beforeEach(() => { requests = server() })
afterEach(() => { cleanup(); vi.unstubAllGlobals() })

const then = (f: () => void) => act(async () => f())
const zone = () => document.querySelector('select')!
const gap = () => screen.getByRole<HTMLInputElement>('spinbutton')
const change = (element: Element, value: string) => then(() => fireEvent.change(element, { target: { value } }))
const save = () => then(() => fireEvent.click(screen.getByRole('button', { name: 'Save' })))
const sent = () => requests[1]!.body as { revision: number; config: Email['config'] }

async function open(e = email, describe = vi.fn()) {
  render(<EmailSettings describe={describe} />)
  await then(() => requests[0]!.reply(e))
}

test('these tests run in a UTC browser', () => expect(timezone).toBe('UTC'))

test('changing only the gap keeps the saved time zone', async () => {
  await open()
  expect(zone().value).toBe('America/Los_Angeles')
  await change(gap(), '7')
  await save()
  expect([requests[1]!.method, requests[1]!.path]).toEqual(['PUT', '/api/email'])
  expect(sent().revision).toBe(4)
  expect(sent().config).toEqual({ ...email.config, gap: 7, password: '' })
})

test('a time zone chosen by hand is sent', async () => {
  await open()
  await change(zone(), 'Europe/Paris')
  await save()
  expect(sent().config.timezone).toBe('Europe/Paris')
})

test("settings never saved suggest the browser's time zone", async () => {
  await open({ ...email, saved: false })
  expect(zone().value).toBe('UTC')
  await save()
  expect(sent().config.timezone).toBe('UTC')
})

const fields = () => [...document.querySelectorAll('input, select')]

test.each([
  ['succeeds', () => requests[1]!.reply({ ...email, revision: 5 })],
  ['is refused', () => requests[1]!.reply({ error: 'Changed somewhere else' }, 409)],
  ['fails', () => requests[1]!.fail()],
])('nothing can be edited while a save is out, until it %s', async (_, answer) => {
  await open()
  await change(gap(), '7')
  await save()
  expect(fields().every(f => f.matches(':disabled'))).toBe(true)
  await then(answer)
  expect(fields().some(f => f.matches(':disabled'))).toBe(false)
})

test('a field that had the focus gets it back after the save', async () => {
  await open()
  gap().focus()
  await then(() => fireEvent.submit(document.querySelector('form')!))
  // a browser takes the focus from a disabled field, which jsdom leaves to us
  gap().blur()
  document.body.focus()
  await then(() => requests[1]!.reply(email))
  expect(document.activeElement).toBe(gap())
})

test('an alert sent at time zero is reported', async () => {
  await open({ ...email, status: { last_sent: 0, error: null } })
  expect(document.body.textContent).toContain('Last alert sent')
})

test("a refusal shows the camera's message and keeps what was typed", async () => {
  const describe = vi.fn()
  await open(email, describe)
  const to = screen.getByDisplayValue<HTMLInputElement>('someone@example.com')
  await change(gap(), '7')
  await change(to, 'other@example.com')
  await change(zone(), 'Europe/Paris')
  await save()
  await then(() => requests[1]!.reply({ error: 'Changed somewhere else' }, 409))
  expect(screen.getByRole('status').textContent).toBe('Changed somewhere else')
  expect([gap().value, to.value, zone().value]).toEqual(['7', 'other@example.com', 'Europe/Paris'])
  expect(describe).toHaveBeenLastCalledWith('Not saved yet')
})
