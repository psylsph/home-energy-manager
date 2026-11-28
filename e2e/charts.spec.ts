import type { Locator, Page } from '@playwright/test';
import { test, expect } from './fixture.js';
import { startBackend, stopBackend } from './backend.js';

// Each spec file runs against a FRESH backend instance so backend-internal
// state (detected device type, armed slots, battery-mode state machine) can't
// leak between spec files. See e2e/backend.ts.
test.beforeAll(async () => {
  await startBackend();
});
test.afterAll(async () => {
  await stopBackend();
});

async function waitForHistoryData(baseUrl: string): Promise<void> {
  const deadline = Date.now() + 20_000;
  while (Date.now() < deadline) {
    const params = new URLSearchParams({
      range: '24h',
      fields: 'battery_power,today_charge_kwh,today_discharge_kwh',
      rolling: 'true',
    });
    const resp = await fetch(`${baseUrl}/api/history?${params}`);
    const body = await resp.json();
    const data = body.data as Record<string, { t: number; v: number }[]> | undefined;
    if (data && Object.values(data).some((points) => points.length > 0)) {
      return;
    }
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  throw new Error('Timed out waiting for history data');
}

async function expectRangeSelected(page: Page, label: string) {
  await expect(page.getByRole('button', { name: label })).toHaveAttribute('aria-pressed', 'true');
}

async function expectLegendToggle(button: Locator) {
  await expect(button).toHaveAttribute('aria-pressed', 'true');
  const muteTitle = await button.getAttribute('title');
  expect(muteTitle).toMatch(/^Mute /);

  await button.click();
  await expect(button).toHaveAttribute('aria-pressed', 'false');
  const showTitle = await button.getAttribute('title');
  expect(showTitle).toBe(muteTitle?.replace('Mute ', 'Show '));

  await button.click();
  await expect(button).toHaveAttribute('aria-pressed', 'true');
  await expect(button).toHaveAttribute('title', muteTitle ?? '');
}

test.describe('Chart ranges', () => {
  test('selected time range is shared between Power and History pages', async ({ page }) => {
    await page.goto('/#/power');
    await expect(page.getByRole('heading', { name: 'Power Flow' })).toBeVisible();

    await page.getByRole('button', { name: '6h' }).click();
    await expectRangeSelected(page, '6h');

    await page.goto('/#/history');
    await expectRangeSelected(page, '6h');

    await page.getByRole('button', { name: '12h' }).click();
    await expectRangeSelected(page, '12h');

    await page.goto('/#/power');
    await expect(page.getByRole('heading', { name: 'Power Flow' })).toBeVisible();
    await expectRangeSelected(page, '12h');
  });

  test('selected time range survives a page reload', async ({ page }) => {
    await page.goto('/#/power');
    await page.evaluate(() => localStorage.removeItem('chartRange'));
    await page.reload();
    await expect(page.getByRole('heading', { name: 'Power Flow' })).toBeVisible();

    await page.getByRole('button', { name: '6h' }).click();
    await expectRangeSelected(page, '6h');

    await page.reload();
    await expect(page.getByRole('heading', { name: 'Power Flow' })).toBeVisible();
    await expectRangeSelected(page, '6h');
  });
});

test.describe('History chart axes', () => {
  test('1h axis keeps distinct time labels when history only contains startup data', async ({ page }) => {
    await page.route('**/api/history?*', async (route) => {
      const url = new URL(route.request().url());
      const fields = (url.searchParams.get('fields') ?? 'soc').split(',');
      const end = Date.now();
      const timestamps = [end - 30_000, end - 20_000, end - 10_000, end];
      const data = Object.fromEntries(fields.map((field) => [
        field,
        timestamps.map((t, index) => ({ t, v: 50 + index })),
      ]));
      await route.fulfill({ json: { ok: true, data } });
    });

    await page.goto('/#/history');
    await page.getByRole('button', { name: '1h', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'SOC %' })).toBeVisible();

    const labels = page
      .locator('.recharts-wrapper').first()
      .locator('.recharts-xAxis .recharts-cartesian-axis-tick-value');
    await expect(labels).toHaveCount(6);
    const text = await labels.allTextContents();
    expect(new Set(text).size).toBe(text.length);
  });
});

test.describe('Chart legends', () => {
  test('Power page legend items can be muted and restored', async ({ page }) => {
    await page.goto('/#/power');
    await expect(page.getByRole('heading', { name: 'Power Flow' })).toBeVisible();

    await expectLegendToggle(page.getByRole('button', { name: 'Battery SOC' }));
  });

  test('History page multi-series legends can be muted and restored', async ({ page, baseUrl }) => {
    await waitForHistoryData(baseUrl);

    await page.goto('/#/history');
    await expect(page.getByRole('heading', { name: 'Charge / Discharge Power' })).toBeVisible();

    await expectLegendToggle(page.getByRole('button', { name: 'Charge' }).first());
  });
});

// Issue #517 (discussion #516): on a large landscape screen the Power Flow
// chart grows so its card fills the window, and the page uses more width;
// phones, portrait screens and the default desktop window keep 320px / 1024px.
test.describe('Power chart sizing', () => {
  async function measure(page: Page) {
    await page.goto('/#/power');
    await expect(page.getByRole('heading', { name: 'Power Flow' })).toBeVisible();
    return page.evaluate(() => {
      const box = (el: Element | null) => el?.getBoundingClientRect() ?? null;
      const area = document.querySelector('[data-testid="power-chart-area"]');
      return {
        area: box(area),
        card: box(area?.parentElement ?? null),
        page: box(document.querySelector('[data-testid="power-page"]')),
        header: box(document.querySelector('header')),
        nav: box(document.querySelector('nav')),
        scrollWidth: document.documentElement.scrollWidth,
        innerWidth: window.innerWidth,
      };
    });
  }

  test('fills a large landscape window', async ({ page }) => {
    await page.setViewportSize({ width: 1600, height: 900 });
    const m = await measure(page);
    expect(m.area!.height).toBeGreaterThan(600);
    expect(m.page!.width).toBeGreaterThan(1024);
    expect(m.scrollWidth).toBeLessThanOrEqual(m.innerWidth);

    // Scrolled to, the whole card sits between the sticky header and the
    // bottom nav: nothing hidden under either.
    const edges = await page.evaluate(() => {
      const card = document.querySelector('[data-testid="power-chart-area"]')!.parentElement!;
      // The card is the last thing on the page: scroll to the end, as a user
      // would, on whichever element scrolls (the document or <main>).
      for (const el of [document.scrollingElement!, document.querySelector('main')!]) {
        el.scrollTop = el.scrollHeight;
      }
      return {
        card: card.getBoundingClientRect().toJSON() as DOMRect,
        header: document.querySelector('header')!.getBoundingClientRect().toJSON() as DOMRect,
        nav: document.querySelector('nav')!.getBoundingClientRect().toJSON() as DOMRect,
      };
    });
    expect(edges.card.top).toBeGreaterThanOrEqual(edges.header.bottom);
    expect(edges.card.bottom).toBeLessThanOrEqual(edges.nav.top);
  });

  test('never shrinks below 320px on a short landscape window', async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 500 });
    const m = await measure(page);
    expect(m.area!.height).toBe(320);
  });

  test('keeps 320px and the 1024px cap in the default desktop window', async ({ page }) => {
    await page.setViewportSize({ width: 940, height: 975 });
    const m = await measure(page);
    expect(m.area!.height).toBe(320);
    expect(m.page!.width).toBeLessThanOrEqual(1024);
  });

  test('keeps 320px on a wide portrait screen', async ({ page }) => {
    await page.setViewportSize({ width: 1080, height: 1920 });
    const m = await measure(page);
    expect(m.area!.height).toBe(320);
  });
});
