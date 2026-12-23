import { vi } from 'vitest'

export type Request = {
  method: string; path: string; body: unknown
  reply: (body?: unknown, status?: number) => void
  fail: () => void
}

/** Stands in for `fetch`: every request waits until the test answers it. */
export function server() {
  const requests: Request[] = []
  vi.stubGlobal('fetch', (path: string, init: RequestInit) => new Promise((resolve, reject) => {
    init.signal?.addEventListener('abort', () => reject(init.signal!.reason))
    requests.push({
      method: init.method!, path, body: init.body ? JSON.parse(init.body as string) : undefined,
      reply: (body, status = 200) => resolve({
        ok: status < 300, status, json: async () => body, text: async () => JSON.stringify(body),
      }),
      fail: () => reject(new TypeError('network')),
    })
  }))
  return requests
}
