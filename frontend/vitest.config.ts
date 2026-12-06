import { fileURLToPath, URL } from 'node:url'
import { svelte } from '@sveltejs/vite-plugin-svelte'
import { defineConfig } from 'vitest/config'

export default defineConfig({
  plugins: [svelte()],
  resolve: {
    alias: {
      $lib: fileURLToPath(new URL('./src/lib', import.meta.url)),
    },
  },
  test: {
    environment: 'happy-dom',
    include: ['src/**/*.test.ts'],
    // Component tests mount the full editor graph and legitimately need more
    // than the 5 s default, especially with several test workers. The heaviest
    // Concat inspectors take ~12 s alone and exceed 30 s when the full suite
    // saturates every worker, so keep a real margin instead of relying on
    // per-command overrides.
    testTimeout: 60_000,
    hookTimeout: 60_000,
  },
})
