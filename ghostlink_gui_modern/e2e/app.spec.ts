import { test, expect } from '@playwright/test'
import {
  E2E_API_KEY,
  E2E_GATEWAY_URL,
  openStudio,
  skipWithoutKey,
} from './helpers'

test.describe('Ghostlink Studio E2E', () => {
  test('loads the app and shows sidebar navigation', async ({ page }) => {
    skipWithoutKey()
    const guard = await openStudio(page)
    await expect(page).toHaveTitle(/Ghostlink/)
    await expect(page.locator('nav')).toBeVisible()
    await guard.expectClean()
  })

  test('can switch between tabs via sidebar', async ({ page }) => {
    skipWithoutKey()
    await openStudio(page)
    const sidebar = page.locator('nav')
    const links = sidebar.locator('a, button')
    const count = await links.count()
    expect(count).toBeGreaterThanOrEqual(2)

    // Actually switch: the active tab is reflected in the sidebar's aria-current.
    await page.getByRole('button', { name: 'Models', exact: true }).click()
    await expect(sidebar.getByRole('button', { name: 'Models', exact: true })).toHaveAttribute(
      'aria-current',
      'page'
    )
  })

  test('shows New Chat button', async ({ page }) => {
    skipWithoutKey()
    const guard = await openStudio(page)
    const newChat = page.getByText('New Chat').or(page.getByText('+ New Chat'))
    await expect(newChat.first()).toBeVisible()
    await guard.expectClean()
  })

  test('metrics endpoint returns data', async ({ request }) => {
    skipWithoutKey()
    // Talk to the control-plane (the same gateway the GUI uses), not
    // ghost-link directly: /api/metrics is bearer-authenticated on both, and
    // the gateway is the supported entry point.
    const response = await request.get(`${E2E_GATEWAY_URL}/api/metrics`, {
      headers: { Authorization: `Bearer ${E2E_API_KEY}` },
    })
    expect(response.ok()).toBeTruthy()
    const body = await response.json()
    expect(body.metrics).toBeDefined()
    expect(typeof body.metrics.throughput).toBe('number')
  })

  test('health endpoint is reachable', async ({ request }) => {
    skipWithoutKey()
    // The control-plane's /health reports its own status ("ok"); it is
    // intentionally unauthenticated for probes, and the key is sent anyway
    // so this also proves the gateway accepts the stack credential.
    const response = await request.get(`${E2E_GATEWAY_URL}/health`, {
      headers: { Authorization: `Bearer ${E2E_API_KEY}` },
    })
    expect(response.ok()).toBeTruthy()
    const body = await response.json()
    expect(body.status).toBe('ok')
  })
})