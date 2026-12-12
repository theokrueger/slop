import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { createContext, runInContext } from "node:vm";

const html = readFileSync(new URL("page.html", import.meta.url), "utf8");
const script = html.match(/<script>([\s\S]*)<\/script>/)[1].replace(/\nboot\(\);\s*$/, "");

function element() {
  const classes = new Set();
  return Object.assign(new EventTarget(), {
    children: [], dataset: {}, style: { setProperty() {} },
    classList: {
      add: (name) => classes.add(name),
      remove: (name) => classes.delete(name),
      contains: (name) => classes.has(name),
    },
    append(...children) { this.children.push(...children); },
    setAttribute() {},
  });
}

function fire(target, type, fields = {}) {
  target.dispatchEvent(Object.assign(new Event(type, { cancelable: true }), fields));
}

function browser() {
  const frames = [], requests = [];
  const board = element(), transport = element(), window = new EventTarget();
  let now = 0;
  const context = createContext({
    board, transport, window, URLSearchParams,
    document: { createElement: element },
    performance: { now: () => now },
    requestAnimationFrame: (callback) => frames.push(callback),
    async fetch(url) {
      assert.ok(url.startsWith("/control?"));
      const body = new Promise((resolve) => requests.push({ query: url.split("?")[1], resolve }));
      return { json: () => body };
    },
  });
  const run = (source) => runInContext(source, context);
  run(script);
  run(`
    apply = () => {};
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
    run, window, key: board.children[0], step: board.children[3], transport,
    frame: () => frames.splice(0).forEach((callback) => callback()),
    wait: (ms) => { now += ms; },
    async expectRequest(query) {
      await setImmediate();
      const expected = query ? [query] : [];
      assert.deepEqual(requests.map((request) => request.query), expected);
      requests.shift()?.resolve({});
    },
  };
}

test("a pointer tap before the next frame sends both key edges", async () => {
  const page = browser();
  fire(page.key, "pointerdown");
  fire(page.key, "pointerup");
  page.frame();
  await page.expectRequest("key.key12=1");
  await page.expectRequest("key.key12=0");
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
  await page.expectRequest("key.key12=1");
  page.wait(1000);
  assert.ok(page.run('locallyFresh("key.key12")'));
  for (const query of ["step=3", "key.key12=0", "button.play=1", "button.play=0"]) {
    await page.expectRequest(query);
  }
  await page.expectRequest();
});

test("continuous knob motion coalesces without crossing distinct step edits", async () => {
  const page = browser();
  page.run('queueKnob("cutoff", 0.1); queueKnob("cutoff", 0.2); queueKnob("resonance", 0.3)');
  await page.expectRequest();
  page.frame();
  await setImmediate();
  page.run('queueKnob("cutoff", 0.4); queueKnob("cutoff", 0.5)');
  fire(page.step, "click");
  fire(page.step, "click");
  page.run('queueKnob("cutoff", 0.6); queueKnob("cutoff", 0.7)');
  for (const query of ["knob.cutoff=0.2&knob.resonance=0.3", "knob.cutoff=0.5", "step=3", "step=3"]) {
    await page.expectRequest(query);
  }
  await page.expectRequest();
  page.frame();
  await page.expectRequest("knob.cutoff=0.7");
  await page.expectRequest();
});
