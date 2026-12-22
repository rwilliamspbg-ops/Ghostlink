import { expect, Page, test } from '@playwright/test'

/**
 * Shared E2E plumbing for the self-contained stack.
 *
 * scripts/e2e-stack.sh starts a disposable llama-server + ghost-link API +
 * control-plane and exports:
 *   E2E_API_KEY      throwaway bearer key (never printed)
 *   E2E_BASE_URL     GUI origin (Vite dev, default http://127.0.0.1:5173)
 *   E2E_GATEWAY_URL  control-plane origin (default http://127.0.0.1:8000)
 *
 * Running `npx playwright test` directly without the script leaves E2E_API_KEY
 * unset; auth-dependent tests skip with an actionable message instead of
 * failing against a missing backend.
 */
export const E2E_API_KEY = process.env.E2E_API_KEY ?? ''
export const E2E_BASE_URL = process.env.E2E_BASE_URL ?? 'http://127.0.0.1:5173'
export const E2E_GATEWAY_URL = process.env.E2E_GATEWAY_URL ?? 'http://127.0.0.1:8000'

/** The first-run gate's dialog (KeyGate.tsx, role=dialog, aria-labelledby). */
export const keyGate = (page: Page) => page.getByRole('dialog', { name: 'API key required' })

export function skipWithoutKey(): void {
  test.skip(E2E_API_KEY.length === 0, 'E2E_API_KEY is not set; run scripts/e2e-stack.sh')
}

/**
 * Drives the real first-run flow: open the GUI, submit the key through the
 * gate, and wait for the shell (sidebar) to replace it.
 */
export async function openStudio(page: Page, apiKey: string = E2E_API_KEY): Promise<EnvConfigGuard> {
  if (apiKey.length === 0) {
    throw new Error('openStudio requires an API key (set E2E_API_KEY or run scripts/e2e-stack.sh)')
  }
  const guard = installEnvConfigGuard(page)
  await page.goto('/')

  const gate = keyGate(page)
  // A cold load always shows the gate (the boot fetches are unauthenticated
  // and get 401), so wait for it before deciding — checking `count()` too
  // early would silently skip entering the key and then race the gate in.
  await expect(gate).toBeVisible({ timeout: 10_000 })
  // Exact: the "Show API key" toggle's label contains the input's label.
  await gate.getByRole('textbox', { name: 'API key', exact: true }).fill(apiKey)
  await gate.getByRole('button', { name: 'Connect' }).click()
  await expect(gate).toHaveCount(0)

  // Shell: sidebar rendered and the gate gone.
  await expect(page.locator('nav')).toBeVisible()
  await expect(keyGate(page)).toHaveCount(0)
  return guard
}

/**
 * Fails the test if /env-config.js came back with an HTTP error or a
 * non-JavaScript MIME type (the classic dev-server SPA-fallback bug where the
 * stub is missing and index.html is served with text/html). The dev server
 * serves a stub, so this should stay clean; a regression in the stub or in
 * index.html's script tag surfaces here instead of as a confusing blank app.
 */
export interface EnvConfigGuard {
  expectClean: () => Promise<void>
}

export function installEnvConfigGuard(page: Page): EnvConfigGuard {
  const problems: string[] = []

  page.on('response', (response) => {
    if (!response.url().includes('/env-config.js')) return
    const status = response.status()
    const contentType = response.headers()['content-type'] ?? ''
    if (status >= 400 || !/javascript/i.test(contentType)) {
      problems.push(`/env-config.js -> HTTP ${status} (${contentType || 'no content-type'})`)
    }
  })

  page.on('console', (message) => {
    if (message.type() !== 'error') return
    const text = message.text()
    // Browsers report MIME/parse failures with the script URL in the text.
    if (/env-config\.js/i.test(text)) problems.push(text)
  })

  return {
    expectClean: async () => {
      expect(problems, problems.join('\n')).toEqual([])
    },
  }
}