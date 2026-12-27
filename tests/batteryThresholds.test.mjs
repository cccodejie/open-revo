import test from 'node:test';
import assert from 'node:assert/strict';
import React from 'react';
import { create, act } from 'react-test-renderer';
import zh from '../locales/zh-CN.json' with { type: 'json' };
import { componentLoader } from './componentLoader.mjs';

// balance preset is active; the custom card remembers a 40% -> 70% window.
const reported = {
  battery_percent: 62, is_ac_online: true, battery_mode: 'balance', battery_limit: 80,
  battery_charge_start: 75, battery_thresholds_supported: true,
  battery_custom: { start: 40, stop: 70 },
};

const CARD_CLASS = {
  long_life: 'battery-mode-long-life',
  balance: 'battery-mode-balance',
  station: 'battery-mode-station',
  custom: 'battery-mode-custom',
};

function fixture(t, host = reported) {
  const requests = [], timers = new Set();
  const load = componentLoader((name) => {
    if (name === 'react') return React;
    if (name === '@tauri-apps/api/core') return { invoke: (command, args) => new Promise((resolve, reject) => {
      requests.push({ command, args, resolve, reject });
    }) };
    if (name === 'lucide-react') return new Proxy({}, { get: () => () => null });
    if (name === '../i18n/I18nContext') return { trText: (text) => text, useI18n: () => ({ i18n: zh }) };
    if (name === './ui') return {
      RevBadge: ({ children }) => React.createElement('span', null, children),
      RevSwitch: ({ checked, onChange }) => React.createElement('input', { type: 'checkbox', checked, onChange }),
      RevButton: ({ children, disabled, loading, onClick }) => React.createElement('button', { disabled: disabled || loading, onClick }, children),
    };
    throw new Error(`Unexpected import: ${name}`);
  }, { console: { ...console, error() {} },
    setInterval: (callback) => { timers.add(callback); return callback; },
    clearInterval: (callback) => timers.delete(callback) });
  const { PowerTuningView } = load('PowerTuningView.tsx');
  let tree;
  act(() => { tree = create(React.createElement(PowerTuningView)); });
  t.after(() => act(() => tree.unmount()));
  const elements = (predicate) => tree.root.findAll((element) => typeof element.type === 'string' && predicate(element.props));
  const state = {
    requests, timers, host,
    get root() { return tree.root; },
    inputs: () => elements((props) => props.className === 'battery-threshold-input'),
    field: (name) => state.inputs()[name === 'stop' ? 1 : 0],
    values: () => state.inputs().map((input) => input.props.value),
    saveButton() { return tree.root.findAll((element) => element.type === 'button' && element.children.join('') === zh.power.bat_threshold_save)[0]; },
    card(mode) {
      return tree.root.findAll((element) => typeof element.type === 'string' && element.props.className?.split(/\s+/).includes(CARD_CLASS[mode]))[0];
    },
    active: (mode) => state.card(mode).props.className.split(/\s+/).includes('active'),
    editor: () => elements((props) => props.className === 'battery-threshold-editor')[0],
    feedback: () => elements((props) => props.className?.startsWith('battery-threshold-feedback'))[0],
    type(name, value) { act(() => { state.field(name).props.onChange({ target: { value } }); }); },
    async complete(request, value, reject = false) { await act(async () => { request[reject ? 'reject' : 'resolve'](value); }); },
    async boot(value = host) {
      assert.equal(state.requests[0].command, 'get_power_settings');
      await state.complete(state.requests[0], value);
    },
    async poll(value) { act(() => { for (const callback of timers) callback(); }); await state.complete(state.requests.at(-1), value); },
  };
  return state;
}

test('custom card shows its saved window and writes it on Save', async (t) => {
  const state = fixture(t, { ...reported, battery_mode: 'custom', battery_limit: 70, battery_charge_start: 40 });
  await state.boot();
  assert.deepEqual(state.values(), ['40', '70']);
  assert.equal(state.active('custom'), true);
  for (const mode of ['long_life', 'balance', 'station']) assert.equal(state.active(mode), false, `${mode} must not be active`);

  state.type('start', '50');
  state.type('stop', '65');
  assert.deepEqual(state.values(), ['50', '65']);
  // Typing alone never touches the hardware.
  assert.equal(state.requests.length, 1);

  act(() => { state.saveButton().props.onClick(); });
  const request = state.requests.at(-1);
  assert.equal(request.command, 'set_battery_charge_thresholds');
  assert.deepEqual({ ...request.args }, { start: 50, stop: 65 });

  // A second Save while the first one is in flight is dropped.
  act(() => { state.saveButton().props.onClick(); });
  assert.equal(state.requests.length, 2);

  const saved = { ...reported, battery_mode: 'custom', battery_limit: 65, battery_charge_start: 50,
    battery_custom: { start: 50, stop: 65 } };
  await state.complete(request, saved);
  assert.deepEqual(state.values(), ['50', '65']);
  assert.equal(state.active('custom'), true);
  assert.equal(state.feedback().props.role, 'status');
  assert.equal(state.feedback().children.join(''),
    `${zh.power.bat_threshold_saved}${zh.power.bat_charge_start_label} 50% / ${zh.power.bat_charge_stop_label} 65%`);
});

test('Enter in a field saves the custom window just like the Save button', async (t) => {
  const state = fixture(t);
  await state.boot();
  state.type('start', '45');
  act(() => { state.field('stop').props.onKeyDown({ key: 'Enter' }); });
  assert.equal(state.requests.at(-1).command, 'set_battery_charge_thresholds');
  assert.deepEqual({ ...state.requests.at(-1).args }, { start: 45, stop: 70 });
  await state.complete(state.requests.at(-1), { ...reported, battery_custom: { start: 45, stop: 70 } });
});

test('windows the battery could not charge in never reach the host', async (t) => {
  const state = fixture(t);
  await state.boot();
  const cases = [['80', '80'], ['90', '80'], ['', '80'], ['0', '80'], ['50', '101'], ['50', '0'], ['12.5', '80'], ['105', '110']];
  for (const [start, stop] of cases) {
    state.type('start', start);
    state.type('stop', stop);
    act(() => { state.saveButton().props.onClick(); });
    assert.equal(state.requests.length, 1, `${start}-${stop} must not be written`);
    assert.equal(state.feedback().props.role, 'alert');
    assert.equal(state.feedback().children.join(''), zh.power.bat_threshold_invalid);
  }
  // A valid window clears the complaint and writes.
  state.type('start', '55');
  state.type('stop', '60');
  act(() => { state.saveButton().props.onClick(); });
  assert.equal(state.requests.length, 2);
  assert.equal(state.feedback().children.join(''), '');
  await state.complete(state.requests.at(-1), reported);
  assert.equal(state.feedback().props.role, 'status');
});

test('a rejected write is reported and the typed values stay put', async (t) => {
  const state = fixture(t);
  await state.boot();
  state.type('start', '60');
  act(() => { state.saveButton().props.onClick(); });
  await state.complete(state.requests.at(-1), 'EC write failed', true);
  assert.equal(state.feedback().props.role, 'alert');
  assert.equal(state.feedback().children.join(''), `${zh.power.bat_threshold_write_failed}EC write failed`);
  assert.equal(state.field('start').props.value, '60');
});

test('custom editor stays clickable and delegates verification to the host even when support flag is false', async (t) => {
  const state = fixture(t, { ...reported, battery_thresholds_supported: false });
  await state.boot();
  // Never lock out the editor from a guessed capability flag: inputs and Save remain clickable.
  assert.ok(state.inputs().every((input) => !input.props.disabled));
  assert.equal(state.saveButton().props.disabled, false);

  state.type('start', '45');
  act(() => { state.saveButton().props.onClick(); });
  assert.equal(state.requests.length, 2, 'Save delegates to host for real write + read-back verification');
  assert.equal(state.requests.at(-1).command, 'set_battery_charge_thresholds');

  // Host reports that this machine has no write channel: show honest error, keep typed values.
  await state.complete(state.requests.at(-1), '当前机型暂不支持自定义充电阈值写入', true);
  assert.equal(state.feedback().props.role, 'alert');
  assert.equal(state.feedback().children.join(''), `${zh.power.bat_threshold_write_failed}当前机型暂不支持自定义充电阈值写入`);
  assert.equal(state.field('start').props.value, '45');
});

test('clicking the editor never selects the card, while card and preset clicks switch modes', async (t) => {
  const state = fixture(t);
  await state.boot();
  let stopped = false;
  act(() => { state.editor().props.onClick({ stopPropagation: () => { stopped = true; } }); });
  assert.ok(stopped, 'the editor must swallow the click');
  assert.equal(state.requests.length, 1);

  // Clicking the custom card re-applies the saved custom window.
  act(() => { state.card('custom').props.onClick(); });
  assert.equal(state.requests.at(-1).command, 'set_battery_mode');
  assert.deepEqual({ ...state.requests.at(-1).args }, { mode: 'custom' });
  await state.complete(state.requests.at(-1), { ...reported, battery_mode: 'custom', battery_limit: 70, battery_charge_start: 40 });
  assert.equal(state.active('custom'), true);

  // Presets remain fixed and selectable, and clear the custom active state.
  act(() => { state.card('station').props.onClick(); });
  assert.equal(state.requests.at(-1).command, 'set_battery_mode');
  assert.deepEqual({ ...state.requests.at(-1).args }, { mode: 'station' });
  await state.complete(state.requests.at(-1), { ...reported, battery_mode: 'station', battery_limit: 60, battery_charge_start: 55 });
  assert.equal(state.active('station'), true);
  assert.equal(state.active('custom'), false);
});

test('polls keep unsaved edits and follow host changes to the saved custom window', async (t) => {
  const state = fixture(t);
  await state.boot();
  state.type('start', '50');
  // Unchanged saved window on a later poll: the unsaved edit survives.
  await state.poll({ ...reported, battery_percent: 63 });
  assert.equal(state.field('start').props.value, '50');

  // Another surface changed the saved custom window: the editor follows.
  await state.poll({ ...reported, battery_mode: 'custom', battery_limit: 55, battery_charge_start: 30,
    battery_custom: { start: 30, stop: 55 } });
  assert.deepEqual(state.values(), ['30', '55']);
});
