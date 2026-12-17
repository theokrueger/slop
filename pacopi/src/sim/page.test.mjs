import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { createContext, runInContext } from "node:vm";

const html = readFileSync(new URL("page.html", import.meta.url), "utf8");
const script = html.match(/<script>([\s\S]*)<\/script>/)[1].replace(/\nboot\(\);\s*$/, "");

function element() {
  const classes = new Set();
  const style = new Map();
  return Object.assign(new EventTarget(), {
    children: [], dataset: {},
    style: { setProperty: (name, value) => style.set(name, value), getPropertyValue: (name) => style.get(name) },
    classList: {
      add: (name) => classes.add(name),
      remove: (name) => classes.delete(name),
      contains: (name) => classes.has(name),
      toggle: (name, on) => on ? classes.add(name) : classes.delete(name),
    },
    append(...children) { this.children.push(...children); },
    setAttribute() {},
  });
}

function fire(target, type, fields = {}) {
  target.dispatchEvent(Object.assign(new Event(type, { cancelable: true }), fields));
}

function snapshot({ session_id = "first", ticks = 0, gate = 0.55 } = {}) {
  return {
    session_id, ticks, buttons: [], octave: 0,
    output: { active_voices: 0, master_volume: 0.8, voices: [] },
    sequences: [{ length: 16, gate, steps: Array(16).fill({ n: 255 }) }],
  };
}

function browser() {
  const frames = [], requests = [], elements = new Map();
  const board = element(), transport = element(), window = new EventTarget();
  const document = {
    activeElement: null,
    createElement: element,
    querySelector(selector) {
      if (!elements.has(selector)) elements.set(selector, element());
      return elements.get(selector);
    },
    querySelectorAll: () => [],
  };
  const gate = document.querySelector("#seqGate");
  let now = 0;
  const context = createContext({
    board, transport, window, URLSearchParams, document,
    performance: { now: () => now },
    requestAnimationFrame: (callback) => frames.push(callback),
    async fetch(url) {
      const body = new Promise((resolve) => requests.push({ url, resolve }));
      return { json: () => body };
    },
  });
  const run = (source) => runInContext(source, context);
  run(script);
  run(`
    buildSim();
    playing = true;
    const key = { name: "key12" };
    makeKey(board, key);
    makeStep(board, { i: 3 });
    const panelKeys = [];
    panelKeys[12] = key;
    bindComputerKeyboard(panelKeys);
    bindHostButton(transport, "play");
  `);
  return {
    run, window, key: board.children[0], stepLed: board.children[1], step: board.children[3], transport, gate,
    frame: () => frames.splice(0).forEach((callback) => callback()),
    wait: (ms) => { now += ms; },
    setGate(value) {
      document.activeElement = gate;
      gate.value = String(value);
      fire(gate, "input");
    },
    async takeRequest(url) {
      await setImmediate();
      assert.deepEqual(requests.map((request) => request.url), url ? [url] : []);
      return requests.shift();
    },
    async expectRequest(url, state = snapshot()) {
      const request = await this.takeRequest(url);
      request?.resolve(state);
      await setImmediate();
    },
  };
}

test("a pointer tap before the next frame sends both key edges", async () => {
  const page = browser();
  fire(page.key, "pointerdown");
  fire(page.key, "pointerup");
  page.frame();
  await page.expectRequest("/control?key.key12=1");
  await page.expectRequest("/control?key.key12=0");
  await page.expectRequest();
});

test("focused step edits and transport edges wait for earlier input", async () => {
  const page = browser();
  fire(page.window, "keydown", { code: "KeyA" });
  page.frame();
  await setImmediate(); // the key press is in flight with its response body held
  fire(page.step, "click");
  fire(page.window, "keyup", { code: "KeyA" });
  fire(page.transport, "pointerdown");
  fire(page.transport, "pointerup");
  await page.expectRequest("/control?key.key12=1");
  page.wait(1000);
  assert.ok(page.run('locallyFresh("key.key12")'));
  for (const query of ["step=3", "key.key12=0", "button.play=1", "button.play=0"]) {
    await page.expectRequest(`/control?${query}`);
  }
  await page.expectRequest();
});

test("continuous knob and GATE motion coalesce without crossing step edits or key edges", async () => {
  const page = browser();
  page.run('queueContinuous("knob.cutoff", 0.1); queueContinuous("knob.cutoff", 0.2);');
  page.run('queueContinuous("knob.resonance", 0.3)');
  page.setGate(0.2);
  page.setGate(0.25);
  await page.expectRequest();
  page.frame();
  await setImmediate();
  page.run('queueContinuous("knob.cutoff", 0.4); queueContinuous("knob.cutoff", 0.5)');
  page.setGate(0.4);
  page.setGate(0.45);
  fire(page.step, "click");
  fire(page.step, "click");
  fire(page.key, "pointerdown");
  page.setGate(0.5);
  page.setGate(0.55);
  fire(page.key, "pointerup");
  page.run('queueContinuous("knob.cutoff", 0.6); queueContinuous("knob.cutoff", 0.7)');
  page.setGate(0.6);
  page.setGate(0.65);
  for (const query of [
    "knob.cutoff=0.2&knob.resonance=0.3&seq.1.gate=0.25",
    "knob.cutoff=0.5&seq.1.gate=0.45",
    "step=3",
    "step=3",
    "key.key12=1",
    "seq.1.gate=0.55",
    "key.key12=0",
  ]) {
    await page.expectRequest(`/control?${query}`);
    assert.equal(Number(page.gate.value), 0.65);
  }
  await page.expectRequest();
  page.frame();
  await page.expectRequest("/control?knob.cutoff=0.7&seq.1.gate=0.65", snapshot({ gate: 0.65 }));
  await page.expectRequest();
  page.wait(1000);
  page.run("refresh()");
  await page.expectRequest("/state", snapshot({ gate: 0.7 }));
  assert.equal(Number(page.gate.value), 0.7); // still focused, but no longer editing
});

test("snapshots from a new server reset tick ordering without accepting a delayed old response", async () => {
  const page = browser();
  page.run("refresh()");
  await page.expectRequest("/state", snapshot({ ticks: 8000, gate: 0.45 }));
  assert.equal(Number(page.gate.value), 0.45);

  page.run("refresh()");
  await page.expectRequest("/state", snapshot({ ticks: 7999, gate: 0.6 }));
  assert.equal(Number(page.gate.value), 0.45);

  page.setGate(0.7);
  page.frame();
  await page.expectRequest("/control?seq.1.gate=0.7", snapshot({ ticks: 8001, gate: 0.7 }));
  page.run("refresh()");
  const delayed = await page.takeRequest("/state");
  fire(page.step, "click");
  await page.expectRequest("/control?step=3", snapshot({ session_id: "second", ticks: 1, gate: 0.35 }));
  assert.equal(Number(page.gate.value), 0.35); // previous session's grace period is gone
  assert.equal(page.run("lastTicks"), 1);

  delayed.resolve(snapshot({ ticks: 8002, gate: 0.9 }));
  await setImmediate();
  assert.equal(Number(page.gate.value), 0.35);

  page.run("refresh()");
  await page.expectRequest("/state", snapshot({ session_id: "second", ticks: 2, gate: 0.4 }));
  assert.equal(Number(page.gate.value), 0.4);

  page.run("refresh()");
  await page.expectRequest("/state", snapshot({ session_id: "third", ticks: 0, gate: 0.55 }));
  assert.equal(Number(page.gate.value), 0.55);
});


test("a late first poll from an unseen server cannot retire the live session", async () => {
  const page = browser();
  page.run("refresh()");
  const delayed = await page.takeRequest("/state");
  page.run("refresh()");
  await page.expectRequest("/state", snapshot({ session_id: "new", ticks: 2, gate: 0.4 }));

  delayed.resolve(snapshot({ session_id: "old", ticks: 8000, gate: 0.9 }));
  await setImmediate();
  assert.equal(Number(page.gate.value), 0.4);

  page.run("refresh()");
  await page.expectRequest("/state", snapshot({ session_id: "new", ticks: 3, gate: 0.5 }));
  assert.equal(Number(page.gate.value), 0.5);
});

test("the virtual panel shows shared step brightness and save feedback", async () => {
  const page = browser();
  const brightness = () => page.stepLed.style.getPropertyValue("--b");
  async function update(level) {
    const state = snapshot();
    state.step_lamps = [0, 0, 0, level];
    page.run("refresh()");
    await page.expectRequest("/state", state);
    return brightness();
  }
  assert.equal(await update(0), 0);
  const occupied = await update(30);
  const focused = await update(70);
  assert.ok(occupied > 0 && focused > occupied && focused < 1);
  assert.equal(await update(255), 1);
  page.run("refresh()");
  await page.expectRequest("/state", { ...snapshot(), save_status: "SAVE FAILED" });
  assert.equal(page.run('document.querySelector("#oSave").textContent'), "SAVE FAILED");
  assert.equal(page.run('document.querySelector("#oSave").className'), "status-bad");
});
