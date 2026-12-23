import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { PasswordSettings } from '../src/Password'
import { server, type Request } from './server'

let requests: Request[]
beforeEach(() => { requests = server() })
afterEach(() => { cleanup(); vi.unstubAllGlobals() })

const then = (f: () => void) => act(async () => f())
const fields = () => ['Current password', 'New password', 'New password again'].map(l => screen.getByLabelText<HTMLInputElement>(l))

test('nothing can be typed while the change is out, which empties the fields', async () => {
  render(<PasswordSettings />)
  for (const [i, value] of ['old password', 'a new password', 'a new password'].entries()) {
    await then(() => fireEvent.change(fields()[i]!, { target: { value } }))
  }
  await then(() => fireEvent.submit(document.querySelector('form')!))
  expect(fields().every(f => f.matches(':disabled'))).toBe(true)
  await then(() => requests.at(-1)!.reply(undefined, 204))
  expect(fields().some(f => f.matches(':disabled'))).toBe(false)
  expect(fields().map(f => f.value)).toEqual(['', '', ''])
})
