import { test, expect } from '@playwright/test'
import {
  E2E_API_KEY,
  E2E_GATEWAY_URL,
  installEnvConfigGuard,
  keyGate,
  openStudio,
  skipWithoutKey,
} from './helpers'

/**
 * First-run key gate (KeyGate.tsx) against the real control-plane.
 *
 * The stack serves the shell without auth but requires a bearer key for
 * /api/*, so a cold page load must show the gate; a wrong key must keep it
 * up with an error; the right key must bootstrap the shell and populate the
 * Models tab from the backend.
 */
test.describe('first-run API key gate', () => {
  test('shows the key gate when no key is configured', async ({ page }) => {
    const guard = installEnvConfigGuard(page)
    await page.goto('/')

    const gate = keyGate(page)
    await expect(gate).toBeVisible()
    await expect(gate.getByRole('textbox', { name: 'API key', exact: true })).toBeVisible()
    await expect(gate.getByRole('button', { name: 'Connect' })).toBeVisible()

    await guard.expectClean()
  })

  test('keeps the gate visible with an error for a wrong key', async ({ page }) => {
    const guard = installEnvConfigGuard(page)
    await page.goto('/')

    const gate = keyGate(page)
    await expect(gate).toBeVisible()

    // Derive a key that cannot be the real one: exact bearer matching, so a
    // suffix is rejected even if E2E_API_KEY happens to be set.
    const wrongKey = `${E2E_API_KEY || 'missing'}-wrong`
    await gate.getByRole('textbox', { name: 'API key', exact: true }).fill(wrongKey)
    await gate.getByRole('button', { name: 'Connect' }).click()

    await expect(gate.getByRole('alert')).toContainText('not accepted')
    // The gate must still be up — a rejected key must not drop the user into
    // an unauthenticated shell.
    await expect(gate).toBeVisible()

    await guard.expectClean()
  })

  test('loads the shell and lists models with the correct key', async ({ page, request }) => {
    skipWithoutKey()

    const guard = await openStudio(page)

    // Models tab, then compare against what the gateway actually serves so
    // the assertion tracks the backend instead of hardcoding a model name.
    await page.getByRole('button', { name: 'Models', exact: true }).click()

    const response = await request.get(`${E2E_GATEWAY_URL}/api/models`, {
      headers: { Authorization: `Bearer ${E2E_API_KEY}` },
    })
    expect(response.ok(), 'gateway /api/models with the stack key').toBeTruthy()
    const body = (await response.json()) as { models?: Array<{ name?: string }> }
    expect(Array.isArray(body.models)).toBe(true)
    expect((body.models ?? []).length).toBeGreaterThan(0)

    const firstModel = body.models?.[0]?.name
    expect(firstModel, 'backend returned a model name').toBeTruthy()
    await expect(page.getByText(firstModel as string).first()).toBeVisible()

    await guard.expectClean()
  })
})