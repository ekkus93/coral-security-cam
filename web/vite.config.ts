/// <reference types="vitest/config" />
import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
export default defineConfig({
  plugins: [react()],
  test: { environment: 'jsdom' },
  // these know light-dark(); for older ones it would be replaced by code that ignores the theme choice
  build: { cssTarget: ['chrome123', 'edge123', 'firefox120', 'safari17.5'] },
})
