// GemLatch ego runner: executes one state-machine state in the ego lite
// task space, then exits. Spawned as
//   ego-browser nodejs -e "globalThis.GEMLATCH_STATE='<args file>';
//                          await import('<this file>')"
// ego scripts do not inherit environment variables and piped stdin is not
// forwarded, so all inputs travel via the args JSON file and the result is
// written to the out JSON file (script stdout is redirected to the CLI's
// stderr, so files are the only reliable channel).

import { readFileSync, writeFileSync } from "node:fs";

const cfgPath = globalThis.GEMLATCH_STATE;
if (!cfgPath) {
  process.stderr.write("@@missing GEMLATCH_STATE\n");
  process.exit(2);
}

const cfg = JSON.parse(readFileSync(cfgPath, "utf8"));
const SPACE = cfg.space || "GemLatch";
const OUT = cfg.out;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function serialize(v) {
  if (v === undefined) return null;
  try {
    return JSON.parse(JSON.stringify(v));
  } catch {
    return null;
  }
}

function takeoverCode(e) {
  const message = String((e && e.message) || e || "");
  if (/USER_IN_CONTROL|user_in_control/i.test(message)) return "user_in_control";
  return null;
}

// Resolve the operative page: prefer the stable p1 label; after the user took
// over and handed the space back, fall back to the page the user was viewing
// (userPage) and finally to a fresh page.
async function resolvePage(task, ownership) {
  try {
    return await task.page("p1");
  } catch (e) {
    if (ownership === "agentDelegatedToUser" && typeof task.userPage === "function") {
      const userPage = await task.userPage();
      if (userPage) return userPage;
    }
    return await task.newPage();
  }
}

async function findTask() {
  const spaces = await listTaskSpaces();
  const entry = spaces.find((s) => s.name === SPACE);
  let task;
  let ownership;
  if (entry) {
    ownership = entry.ownership;
    if (ownership === "user") {
      // Agent finished and kept pages; claim them back as-is.
      task = await claimTaskSpace(SPACE);
    } else if (ownership === "agentDelegatedToUser") {
      // The user is actively controlling the space (manual takeover or
      // handOff). Never steal control back silently: fail with a stable code
      // so GemLatch pauses until the user hands the space back in ego.
      throw new Error("EGO_TASK_SPACE_USER_IN_CONTROL: user is controlling the task space; hand it back in ego, then retry");
    } else {
      task = await useTaskSpace(SPACE);
    }
  } else {
    ownership = "agent";
    task = await createTaskSpace(SPACE);
  }
  return { task, ownership };
}

// Runtime.evaluate with CDP semantics (returnByValue + awaitPromise), falling
// back to page.evaluate when the page.cdp binding is unavailable.
async function evalExpression(page, expr, timeoutMs) {
  if (typeof page.cdp === "function") {
    const res = await page.cdp(
      "Runtime.evaluate",
      { expression: String(expr || ""), returnByValue: true, awaitPromise: true },
      { timeout: timeoutMs || 30000 },
    );
    // Shape may be the raw CDP response or an unwrapped result.
    if (res && res.exceptionDetails) {
      return { exception: JSON.stringify(res.exceptionDetails).slice(0, 2000) };
    }
    if (res && res.result && res.result.result) {
      return { value: serialize(res.result.result.value) };
    }
    if (res && res.result && "value" in res.result) {
      return { value: serialize(res.result.value) };
    }
    return { value: serialize(res) };
  }
  return { value: serialize(await page.evaluate(String(expr || ""))) };
}

async function executeState(page, state, args) {
  switch (state) {
    case "ping":
      return "pong";
    case "url": {
      const res = await evalExpression(page, "location.href || ''", 10000);
      if (res.exception) throw new Error(res.exception);
      return res.value;
    }
    case "eval": {
      const res = await evalExpression(page, args.expr, Number(args.timeoutMs) || 30000);
      return res; // {value} or {exception}; cdp.rs maps exceptionDetails
    }
    case "goto":
      try {
        await page.goto(String(args.url || ""));
      } catch (e) {
        // Heavy pages (Gemini) can exceed the load-event timeout even though
        // navigation committed; treat that as success for driver purposes.
        const message = String((e && e.message) || e);
        if (!/navigation committed/i.test(message)) {
          throw e;
        }
        await sleep(500);
      }
      return true;
    case "insertText": {
      const text = String(args.text || "");
      if (typeof page.keyboard.insertText === "function") {
        await page.keyboard.insertText(text);
      } else {
        await page.keyboard.type(text);
      }
      return true;
    }
    case "press":
      await page.keyboard.press(String(args.key || ""));
      return true;
    case "click":
      await page.mouse.click(Number(args.x), Number(args.y));
      return true;
    case "setInputFiles":
      await page.setInputFiles(
        String(args.selector || "input[type=file]"),
        args.files || [],
      );
      return true;
    default:
      throw new Error("unknown state " + state);
  }
}

// Hand the task space back to the user after delegate work ends. Runs without
// findTask/resolvePage: it must never claim the space back or create a new one.
// Only releases while the agent still owns the space; a user takeover or an
// already-released space is reported, never disturbed.
async function runFinish(args) {
  const spaces = await listTaskSpaces();
  const entry = spaces.find((s) => s.name === SPACE);
  if (!entry) return { released: false, reason: "space_absent" };
  const ownership = String(entry.ownership || "");
  if (ownership === "agentDelegatedToUser") {
    return { released: false, reason: "user_in_control" };
  }
  if (ownership === "user") {
    return { released: false, reason: "already_released" };
  }
  const keep = Array.isArray(args.keep)
    ? args.keep.filter((label) => typeof label === "string")
    : [];
  try {
    const task = await useTaskSpace(SPACE);
    await task.finish({ keep });
    return { released: true, keep };
  } catch (e) {
    if (takeoverCode(e)) {
      return { released: false, reason: "user_in_control" };
    }
    if (keep.length === 0) {
      throw e;
    }
    // A stale keep label can fail finish; close the agent pages instead so the
    // release still happens (the Gemini tab is disposable).
    const task = await useTaskSpace(SPACE);
    await task.finish({ keep: [] });
    return { released: true, keep: [] };
  }
}

async function main() {
  const state = String(cfg.state || "");
  if (state === "finish") {
    writeFileSync(OUT, JSON.stringify({ ok: true, value: await runFinish(cfg.args || {}) }));
    process.exit(0);
  }
  const { task, ownership } = await findTask();
  const page = await resolvePage(task, ownership);
  let value;
  try {
    value = await executeState(page, state, cfg.args || {});
  } catch (e) {
    // User takeover blocks browser-modifying ops mid-state; surface a stable
    // code so the Rust side can fail fast with a clear reason.
    const code = takeoverCode(e);
    if (code) {
      writeFileSync(OUT, JSON.stringify({ ok: false, code, error: String((e && e.message) || e).slice(0, 1500) }));
      process.exit(2);
    }
    throw e;
  }
  writeFileSync(OUT, JSON.stringify({ ok: true, value }));
  process.exit(0);
}

main().catch((e) => {
  try {
    const code = takeoverCode(e);
    const payload = { ok: false, error: String((e && e.message) || e).slice(0, 1500) };
    if (code) payload.code = code;
    writeFileSync(OUT, JSON.stringify(payload));
  } catch {}
  process.exit(2);
});
