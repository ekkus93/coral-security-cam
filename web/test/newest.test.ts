import { expect, test } from 'vitest'
import { newest } from '../src/newest'

test('only the latest request issued counts, in whatever order the replies come', () => {
  const { ask } = newest()
  const [a, b, c] = [ask(), ask(), ask()]
  expect([b(), a(), c(), a(), b()]).toEqual([false, false, true, false, false])
})

test('a request is pending until its own reply arrives', () => {
  const { ask, pending } = newest()
  expect(pending()).toBe(false)
  const a = ask()
  const b = ask()
  a()
  expect(pending()).toBe(true)
  b()
  expect(pending()).toBe(false)
})

test('nothing asked before forgetting counts or is waited for after it', () => {
  const { ask, pending, forget } = newest()
  const a = ask()
  forget()
  expect(pending()).toBe(false)
  expect(a()).toBe(false)
  expect(ask()()).toBe(true)
})
