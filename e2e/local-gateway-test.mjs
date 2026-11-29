/**
 * Local-only Gateway integration test.
 *
 * Starts the GivEnergy Simulator with Gateway12kW profile and the headless
 * backend, then verifies Gateway-specific data via the REST API.
 *
 * MUST NOT BE RUN ON GITHUB PIPELINE (per AGENTS.md).
 *
 * Usage: node e2e/local-gateway-test.mjs
 */

import { spawn } from 'child_process';
import * as path from 'path';
import * as os from 'os';
import { fileURLToPath } from 'url';
import { setTimeout as sleep } from 'timers/promises';
import { writeTestSettings } from './test-settings.mjs';
import { killPort } from './port-cleanup.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

const MODBUS_PORT = 18999;
const HTTP_PORT = 17347;
const HOME_DIR = os.homedir();

const SIMULATOR_PATH = path.resolve(
  HOME_DIR, 'repos', 'givenergy-simulator', 'target', 'release', 'sim-api',
);
const BACKEND_PATH = path.resolve(
  __dirname, '..', 'src-tauri', 'target', 'release', 'givenergy-local',
);
const DIST_DIR = path.resolve(__dirname, '..', 'dist');

let activeSimulator = null;
let activeBackend = null;

// This script is also used directly, outside Playwright's teardown hooks.
// Ensure Ctrl+C, an uncaught error, or runner termination cannot leave either
// owned child listening on its fixed test port.
process.on('exit', () => {
  activeBackend?.kill('SIGKILL');
  activeSimulator?.kill('SIGKILL');
  killPort(MODBUS_PORT);
  killPort(HTTP_PORT);
});

async function startSimulator() {
  console.log(`[gateway-test] Starting simulator on port ${MODBUS_PORT}...`);
  const proc = spawn(SIMULATOR_PATH, [
    'simulate',
    '--inverter', 'Gateway12kW',
    '--batteries', '1',
    '--battery-size', '13.5',
    '--soc', '65',
    '--solar-peak', '4000',
    '--load-profile', 'family',
    '--weather', 'clear',
    '--tick-interval', '5',
    '--modbus', `127.0.0.1:${MODBUS_PORT}`,
  ], { stdio: ['ignore', 'pipe', 'pipe'] });
  proc.stdout.on('data', d => process.stdout.write(`[sim] ${d}`));
  proc.stderr.on('data', d => process.stderr.write(`[sim:err] ${d}`));
  proc.on('exit', code => console.log(`[gateway-test] Simulator exited (${code})`));
  await sleep(2000);
  return proc;
}

async function startBackend() {
  console.log(`[gateway-test] Starting backend on port ${HTTP_PORT}...`);

  // Use the shared isolation helper. The previous version of this script
  // only set HOME and never set GIVENERGY_LOCAL_CONFIG_DIR, which meant a
  // dirs-crate quirk on certain platforms could fall back to the user's
  // real ~/.givenergy-local/ config — silently testing against production
  // settings. The helper enforces both env vars, plus writes a complete
  // test settings.json with disable_auto_discovery: true so the backend
  // can't scan the LAN if the simulator is slow to accept.
  const settingsFixture = await writeTestSettings({
    tag: 'gateway',
    host: '127.0.0.1',
    port: MODBUS_PORT,
    httpPort: HTTP_PORT,
    pollInterval: 5,
    writePacingMs: 25,
  });

  const proc = spawn(BACKEND_PATH, ['--headless', '--port', String(HTTP_PORT), '--dist', DIST_DIR], {
    stdio: ['ignore', 'pipe', 'pipe'],
    env: { ...process.env, ...settingsFixture.env, RUST_LOG: 'warn' },
  });
  proc.stdout.on('data', d => process.stdout.write(`[backend] ${d}`));
  proc.stderr.on('data', d => process.stderr.write(`[backend:err] ${d}`));
  proc.on('exit', code => console.log(`[gateway-test] Backend exited (${code})`));
  await sleep(3000);
  return { proc, settingsFixture };
}

async function fetchJson(url) {
  const resp = await fetch(url);
  if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
  return resp.json();
}

async function waitForConnection(baseUrl, maxRetries = 20) {
  for (let i = 0; i < maxRetries; i++) {
    try {
      const status = await fetchJson(`${baseUrl}/api/status`);
      if (status.connection === 'connected') return status;
    } catch { /* retry */ }
    await sleep(1000);
  }
  throw new Error('Timed out waiting for connection');
}

async function waitForSnapshot(baseUrl, maxRetries = 15) {
  for (let i = 0; i < maxRetries; i++) {
    try {
      const snap = await fetchJson(`${baseUrl}/api/snapshot`);
      if (snap?.data?.device_type_code) return snap.data;
    } catch { /* retry */ }
    await sleep(1000);
  }
  throw new Error('Timed out waiting for snapshot');
}

async function main() {
  let passed = 0, failed = 0;
  function assert(label, condition, detail = '') {
    if (condition) { console.log(`  ✅ ${label}`); passed++; }
    else { console.log(`  ❌ ${label}${detail ? ': ' + detail : ''}`); failed++; }
  }

  console.log('================================================');
  console.log('  Gateway Integration Test');
  console.log('================================================\n');

  killPort(MODBUS_PORT); killPort(HTTP_PORT);
  await sleep(500);

  const sim = await startSimulator();
  activeSimulator = sim;
  const { proc: backend, settingsFixture } = await startBackend();
  activeBackend = backend;

  try {
    const baseUrl = `http://127.0.0.1:${HTTP_PORT}`;
    await waitForConnection(baseUrl);
    const snap = await waitForSnapshot(baseUrl);

    assert('Snapshot received', !!snap);
    assert('Device type code is 7001', snap.device_type_code === '7001', `Got ${snap.device_type_code}`);
    assert('Device display is Gateway', snap.device_type_display === 'Gateway', `Got ${snap.device_type_display}`);
    assert('Software version present', /^GA[A-Z0-9]{2}\d{4}$/.test(snap.gateway_software_version ?? ''), `Got ${snap.gateway_software_version}`);
    assert('AIO1 serial decoded from IR 1841', snap.per_aio_serial?.[0] === 'SA24230001', `Got ${JSON.stringify(snap.per_aio_serial)}`);
    assert('AIO2 and AIO3 serials empty for one AIO', !snap.per_aio_serial?.[1] && !snap.per_aio_serial?.[2], `Got ${JSON.stringify(snap.per_aio_serial)}`);
    assert('Parallel AIO count = 1', snap.parallel_aio_count === 1, `Got ${snap.parallel_aio_count}`);
    assert('Parallel AIO online = 1', snap.parallel_aio_online === 1, `Got ${snap.parallel_aio_online}`);
    assert('AIO1 SOC in range', (snap.per_aio_soc?.[0] ?? 0) > 0 && snap.per_aio_soc[0] <= 100, `Got ${snap.per_aio_soc?.[0]}`);
    assert('Battery capacity ~13.5 kWh', Math.abs(snap.battery_capacity_kwh - 13.5) < 0.1, `Got ${snap.battery_capacity_kwh}`);
    assert('Max battery power = 6000W', snap.max_battery_power_w === 6000, `Got ${snap.max_battery_power_w}`);
    assert('First inverter serial present', !!snap.first_inverter_serial);
    assert('Solar power >= 0', snap.solar_power >= 0, `Got ${snap.solar_power}`);
    assert('Home power >= 0', snap.home_power >= 0, `Got ${snap.home_power}`);
    assert('Grid frequency is unavailable', snap.grid_frequency === null, `Got ${snap.grid_frequency}`);
    assert('No faults', Array.isArray(snap.gateway_fault_codes) && snap.gateway_fault_codes.length === 0);
    // Issue #519: GivTCP shows a Gateway's own schedule copy only while more
    // than one AIO is online in parallel, so with one there are no slots.
    assert('No schedule slots with one AIO', snap.max_charge_slots === 0 && snap.max_discharge_slots === 0,
      `Got ${snap.max_charge_slots}/${snap.max_discharge_slots}`);

    // Issue #428: a Gateway keeps its own copy of the battery settings and
    // doesn't pass writes to the AIO, so battery controls are refused.
    for (const [path, body] of [
      ['/api/control/reserve', { soc: 20 }],
      ['/api/control/charge-slot', { slot: 1, enabled: true, start_hour: 2, start_minute: 10, end_hour: 4, end_minute: 59, target_soc: 100 }],
      ['/api/control/force-charge', { minutes: 30 }],
    ]) {
      const resp = await fetch(`${baseUrl}${path}`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(body),
      });
      const reply = await resp.json().catch(() => ({}));
      assert(`${path} refused on a Gateway`, resp.status === 400 && /Gateway/.test(reply.error ?? ''), `Got ${resp.status} ${JSON.stringify(reply)}`);
    }
    const clock = await fetch(`${baseUrl}/api/control/sync-clock`, { method: 'POST' });
    assert('Sync clock still accepted on a Gateway', clock.status === 200, `Got ${clock.status}`);

    // API endpoints respond
    const statusResp = await fetchJson(`${baseUrl}/api/status`);
    assert('Status API responds', statusResp.ok !== false);

    const now = Math.floor(Date.now() / 1000);
    const history = await fetchJson(`${baseUrl}/api/history?range=today&t=${now}`);
    assert('History API responds', !!history);

    console.log(`\n================================================`);
    console.log(`  Results: ${passed} passed, ${failed} failed`);
    console.log(`================================================\n`);
  } finally {
    backend.kill('SIGTERM'); sim.kill('SIGTERM');
    await sleep(1000);
    backend.kill('SIGKILL'); sim.kill('SIGKILL');
    try { await settingsFixture.cleanup(); } catch { /* best effort */ }
    killPort(MODBUS_PORT); killPort(HTTP_PORT);
    activeBackend = null;
    activeSimulator = null;
  }
  process.exit(failed > 0 ? 1 : 0);
}

main().catch(err => { console.error('[gateway-test] Fatal:', err); process.exit(1); });
