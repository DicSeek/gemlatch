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

function describeTabs(tabs) {
  return tabs.filter((tab) => tab.label && tab.targetId)
    .map(({targetId, title, url}) => ({targetId, title: title || "", url: url || ""}));
}

async function resolvePage(task, targetId) {
  const matches = (await task.tabs()).filter((tab) => tab.targetId === targetId && tab.label);
  if (matches.length !== 1) throw new Error("the selected ego target is no longer available");
  return task.page(matches[0].label);
}

async function findTask(createIfMissing) {
  const spaces = await listTaskSpaces();
  const entry = spaces.find((s) => s.name === SPACE);
  let task;
  if (entry) {
    const ownership = entry.ownership;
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
  } else if (createIfMissing) {
    return { task: await createTaskSpace(SPACE), created: true };
  } else {
    throw new Error("the original ego task space is no longer available");
  }
  return { task, created: false };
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
async function runFinish() {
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
  try {
    const task = await useTaskSpace(SPACE);
    const tabs = await task.tabs();
    if (tabs.some(tab => tab.openedBy === "agent" && !isOwnedBlank(tab))) {
      return { released: false, reason: "agent_task_page_retained" };
    }
    const keep = tabs.filter(tab => !isOwnedBlank(tab)).map(({label}) => label).filter(Boolean);
    await task.finish({ keep });
    return { released: true, keep };
  } catch (e) {
    if (takeoverCode(e)) {
      return { released: false, reason: "user_in_control" };
    }
    // A failed handback must not turn into a request to close the working tab.
    throw e;
  }
}

async function deleteOwnedHistory(page, scripts, args, stillOwned) {
  if (!scripts) return "history_chat_id_unconfirmed";
  const evalOnOriginal = async (script) => {
    if (!await stillOwned()) return null;
    const expression = `location.href === ${JSON.stringify(args.url)} ? (${script}) : null`;
    return (await evalExpression(page, expression, 4000)).value;
  };
  const inspect = async (script) => {
    const value = await evalOnOriginal(script);
    return typeof value === "string" ? JSON.parse(value) : value;
  };
  let found = false;
  for (let attempt = 0; attempt < 12; attempt++) {
    const item = await inspect(scripts.find_item);
    if (!item) return "target_or_owner_changed";
    if (item.state === "found") {
      found = true;
      break;
    }
    if (item.state === "missing") break;
    await sleep(250);
  }
  if (!found) return "history_conversation_not_found";
  if (await evalOnOriginal(scripts.click_actions) !== "ok") return "history_menu_not_found";
  let opened = false;
  for (let attempt = 0; attempt < 8; attempt++) {
    const result = await evalOnOriginal(scripts.click_delete_button);
    if (result === null) return "target_or_owner_changed";
    if (result === true) {
      opened = true;
      break;
    }
    await sleep(150);
  }
  if (!opened) return "history_delete_option_not_found";
  let dialog = null;
  for (let attempt = 0; attempt < 8; attempt++) {
    dialog = await inspect(scripts.find_dialog);
    if (dialog?.has_confirm) break;
    await sleep(150);
  }
  if (!dialog?.has_confirm) return "history_delete_dialog_unconfirmed";
  const probe = await evalOnOriginal(args.probe);
  if (!probe || probe.last_user_task_id !== args.taskId || probe.generating ||
      probe.approval_card_visible || probe.captcha_required || probe.login_redirect ||
      probe.rate_limited || !probe.input_empty) return "history_task_state_changed";
  if (await evalOnOriginal(scripts.click_confirm) !== true) return "history_delete_dialog_unconfirmed";
  for (let attempt = 0; attempt < 10; attempt++) {
    if (!await stillOwned(true)) return "target_or_owner_changed";
    if ((await evalExpression(page, scripts.check_gone, 4000)).value === true) return null;
    await sleep(200);
  }
  return "history_delete_unconfirmed";
}

function taskChatKey(rawUrl) {
  if (!/^https:\/\/gemini\.google\.com\/(?:u\/\d+\/)?app\/[^/?#]+\/?(?:[?#].*)?$/.test(rawUrl || "")) {
    return null;
  }
  const url = new URL(rawUrl);
  url.searchParams.delete("hl");
  url.searchParams.sort();
  return url.pathname + url.search;
}

async function closeFinished(args) {
  const entry = (await listTaskSpaces()).find((space) => space.name === SPACE);
  if (!entry) return { closed: false, reason: "space_absent" };
  if (entry.ownership === "agentDelegatedToUser") return { closed: false, reason: "user_in_control" };
  if (entry.ownership !== "agent") return { closed: false, reason: "space_not_agent_owned" };
  const task = await useTaskSpace(SPACE);
  const candidate = (await task.tabs()).find((tab) => tab.targetId === args.targetId);
  if (!candidate) return { closed: false, reason: "target_absent" };
  if (!candidate.label || candidate.openedBy !== "agent" || candidate.url !== args.url) {
    return { closed: false, reason: "target_changed_or_unowned" };
  }
  const page = task.page(candidate.label);
  const probe = (await evalExpression(page, args.probe, 5000)).value;
  if (!probe || probe.url !== args.url || (probe.last_user_task_id && probe.last_user_task_id !== args.taskId)) {
    return { closed: false, reason: "task_target_mismatch" };
  }
  if (!probe.last_user_task_id || (probe.approval_card_visible && !args.terminalApproval) ||
      probe.login_redirect || probe.captcha_required || probe.rate_limited) {
    return { closed: false, reason: "page_not_settled_for_task" };
  }
  if (probe.generating) return { closed: false, reason: "generating" };
  if ((!args.terminalApproval && !(probe.reply_count > 0)) || !probe.input_ready || !probe.input_empty) {
    return { closed: false, reason: "editor_not_idle" };
  }
  if (args.inspectOnly) {
    return { closed: false, reason: "reply_ready", reply: probe.last_reply };
  }
  if (args.expectedReply !== undefined && probe.last_reply !== args.expectedReply) {
    return { closed: false, reason: "reply_changed" };
  }
  const stillOwned = async (afterDeletion = false) => {
    const owner = (await listTaskSpaces()).find((space) => space.name === SPACE);
    if (owner?.ownership !== "agent") return false;
    const tabs = await task.tabs();
    const current = tabs.find((tab) => tab.targetId === args.targetId);
    const backToHome = afterDeletion && /^https:\/\/gemini\.google\.com\/app\/?(?:[?#].*)?$/.test(current?.url || "");
    return current?.label === candidate.label && current.openedBy === "agent" &&
      (current.url === args.url || backToHome) &&
      (args.historyCleanup === undefined ||
       !tabs.some((tab) => tab.targetId !== args.targetId && tab.url === args.url));
  };
  if (!await stillOwned()) return { closed: false, reason: "target_or_owner_changed" };
  const deleteHistory = args.historyCleanup !== undefined;
  if (deleteHistory) {
    const reason = await deleteOwnedHistory(page, args.historyCleanup, args, stillOwned);
    if (reason) return { closed: false, reason };
    if (!await stillOwned(true)) return { closed: false, reason: "target_or_owner_changed", historyDeleted: true };
  }
  try {
    await page.close();
  } catch (error) {
    if ((await task.tabs()).some(tab => tab.targetId === args.targetId)) throw error;
  }
  const remaining = await task.tabs();
  if (remaining.some(tab => tab.targetId === args.targetId)) {
    return { closed: false, reason: "close_not_confirmed", remainingTabs: remaining.length };
  }
  return { closed: true, remainingTabs: remaining.length, historyDeleted: deleteHistory };
}

function isOwnedBlank(tab) {
  return tab?.targetId && tab.openedBy === "agent" &&
    (tab.url === "about:blank" || tab.url === "chrome://newtab/");
}

async function readQuota(args) {
  const owner = (await listTaskSpaces()).find((space) => space.name === SPACE);
  if (owner?.ownership !== "agent") throw new Error("quota read requires an agent-owned space");
  const task = await useTaskSpace(SPACE);
  const probe = `(() => {
    if (location.origin !== "https://gemini.google.com") return null;
    const lines = document.body.innerText.split("\\n").map(line => line.trim()).filter(Boolean);
    if (!lines.some(line => /^(用量限额|使用限额|使用限制|usage limits?)$/i.test(line))) return null;
    const keep = /^(当前用量|每周限额|当前限额|current usage|weekly usage|weekly limit|已使用\\s*\\d+(?:\\.\\d+)?\\s*%|\\d+(?:\\.\\d+)?\\s*%\\s*used|重置时间[：:]|(?:resets?|refreshes?)\\b)/i;
    return {
      lines: lines.filter(line => keep.test(line)).slice(0, 30),
      timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone,
      timeOrigin: performance.timeOrigin,
    };
  })()`;
  const tabs = (await task.tabs()).filter(tab => tab.label && tab.openedBy === "agent" &&
    tab.url?.startsWith("https://gemini.google.com/") && (!args.targetId || tab.targetId === args.targetId));
  const matches = [];
  for (const tab of tabs) {
    const page = task.page(tab.label);
    const before = (await evalExpression(page, probe, 5000)).value;
    if (before?.timeOrigin) matches.push({ tab, page, before });
  }
  if (matches.length === 0) return null;
  if (matches.length > 1) throw new Error("multiple Usage Limits pages match; supply --target-id");
  const [{ tab, page, before }] = matches;
  const current = (await task.tabs()).find(({targetId}) => targetId === tab.targetId);
  const currentOwner = (await listTaskSpaces()).find((space) => space.name === SPACE);
  if (currentOwner?.ownership !== "agent" || current?.label !== tab.label || current.openedBy !== "agent" || current.url !== tab.url) {
    throw new Error("quota target changed before refresh");
  }
  await page.reload();
  for (let attempt = 0; attempt < 12; attempt++) {
    const after = (await evalExpression(page, probe, 5000)).value;
    if (after?.timeOrigin > before.timeOrigin &&
        after.lines.some(line => /%|重置时间|resets?|refreshes?/i.test(line))) {
      return { ...after, refreshed: true };
    }
    await sleep(500);
  }
  throw new Error("fresh Gemini Usage Limits data did not appear after refresh");
}

async function main() {
  const state = String(cfg.state || "");
  if (state === "finish") {
    writeFileSync(OUT, JSON.stringify({ ok: true, value: await runFinish() }));
    process.exit(0);
  }
  const args = cfg.args || {};
  let value;
  try {
    if (state === "ping") {
      await listTaskSpaces();
      writeFileSync(OUT, JSON.stringify({ ok: true, value: "pong" }));
      return;
    }
    if (state === "decideApproval") {
      const owner = (await listTaskSpaces()).find(space => space.name === SPACE);
      if (owner?.ownership !== "agent") throw new Error("approval requires the original agent-owned space");
      const task = await useTaskSpace(SPACE);
      const tab = (await task.tabs()).find(tab => tab.targetId === args.targetId);
      if (!tab?.label || tab.url !== args.url) throw new Error("approval target or URL changed");
      if (args.requireAgentTab && tab.openedBy !== "agent") {
        throw new Error("automatic approval requires an agent-created tab");
      }
      const result = await evalExpression(task.page(tab.label), args.expression, 5000);
      if (!result.value) throw new Error("approval could not be confirmed on the original page");
      writeFileSync(OUT, JSON.stringify({ ok: true, value: result.value }));
      return;
    }
    if (state === "inspectSlot") {
      const owner = (await listTaskSpaces()).find(space => space.name === SPACE);
      let gone = !owner;
      if (owner?.ownership === "agent") {
        const task = await useTaskSpace(SPACE);
        const tabs = await task.tabs();
        gone = args.targetId ? !tabs.some(tab => tab.targetId === args.targetId)
          : !tabs.some(tab => tab.openedBy === "agent" && !isOwnedBlank(tab));
        if (args.inspectOnly || (!gone && args.unsubmittedTask)) {
          const siblings = new Set(args.siblingTargets || []);
          if (!args.targetId) {
            gone = !tabs.some(tab => tab.openedBy === "agent" && !siblings.has(tab.targetId));
          }
          if (!gone && args.unsubmittedTask && args.probe) {
            const candidates = tabs.filter(tab => args.targetId ? tab.targetId === args.targetId
              : tab.openedBy === "agent" && !siblings.has(tab.targetId));
            gone = candidates.length > 0;
            for (const tab of candidates) {
              if (!tab.label || tab.openedBy !== "agent" || !taskChatKey(tab.url)) {
                gone = false;
                break;
              }
              const probe = (await evalExpression(task.page(tab.label), args.probe, 5000)).value;
              if (probe?.url !== tab.url || !probe.last_user_task_id ||
                  probe.last_user_task_id === args.unsubmittedTask) {
                gone = false;
                break;
              }
            }
          }
        } else if (!args.targetId && gone && tabs.some(isOwnedBlank)) {
          if (tabs.some(tab => tab.openedBy === "agent" && !isOwnedBlank(tab))) {
            gone = false;
          } else {
            const keep = tabs.filter(tab => !isOwnedBlank(tab)).map(tab => tab.label).filter(Boolean);
            await task.finish({ keep });
          }
        } else if (gone && tabs.length === 0) {
          await task.finish({ keep: [] });
        }
      }
      writeFileSync(OUT, JSON.stringify({ ok: true, value: { gone } }));
      return;
    }
    if (state === "inspectTaskTarget") {
      const owner = (await listTaskSpaces()).find(space => space.name === SPACE);
      const reason = owner?.ownership === "agentDelegatedToUser" && args.watch
        ? "user_in_control" : owner ? "space_not_agent_owned" : "space_absent";
      let result = { generating: null, reason };
      if (owner?.ownership === "agent") {
        const task = await useTaskSpace(SPACE);
        const tab = (await task.tabs()).find(tab => tab.targetId === args.targetId);
        result.reason = tab ? "target_changed_or_unowned" : "target_absent";
        const chatKey = args.watch ? taskChatKey(tab?.url) : null;
        const boundUrl = args.watch
          ? chatKey !== null && (!args.url || taskChatKey(args.url) === chatKey)
          : tab?.url === args.url;
        if (tab?.label && tab.openedBy === "agent" && boundUrl) {
          const probe = (await evalExpression(task.page(tab.label), args.probe, 5000)).value;
          result.reason = "task_target_mismatch";
          if (probe?.url === tab.url && probe.last_user_task_id === args.taskId) {
            result = {
              generating: probe.generating === true,
              reason: probe.generating ? "generating" : probe.approval_card_visible
                ? "approval_visible" : probe.input_empty ? "idle" : "editor_not_idle",
            };
            if (args.watch) {
              result.chat_url = probe.url;
              if (probe.response_activity) result.response_activity = probe.response_activity;
              if (probe.browser_notification) result.browser_notification = probe.browser_notification;
              if (probe.login_redirect) result.reason = "login_required";
              else if (probe.captcha_required) result.reason = "verification_required";
              else if (probe.rate_limited) result.reason = "rate_limited";
              else if (probe.approval_card_visible) result.reason = "approval_visible";
              else if (!probe.generating && !probe.input_ready) result.reason = "editor_not_idle";
              else if (result.reason === "idle" && probe.response_activity?.tool_limit) result.reason = "tool_limit";
              else if (result.reason === "idle" && probe.response_activity?.turn_complete) result.reason = "turn_complete";
            }
          }
        }
      }
      writeFileSync(OUT, JSON.stringify({ ok: true, value: result }));
      return;
    }
    if (state === "closeFinished") {
      writeFileSync(OUT, JSON.stringify({ ok: true, value: await closeFinished(args) }));
      return;
    }
    if (state === "readQuota") {
      writeFileSync(OUT, JSON.stringify({ ok: true, value: await readQuota(args) }));
      return;
    }
    if (state === "list" && !args.existingOnly && !(await listTaskSpaces()).some((space) => space.name === SPACE)) {
      writeFileSync(OUT, JSON.stringify({ ok: true, value: [] }));
      return;
    }
    const { task } = await findTask(state === "open");
    if (state === "list") {
      value = describeTabs(await task.tabs());
    } else if (state === "open") {
      const tabs = await task.tabs();
      const before = new Set(tabs.map(({targetId}) => targetId));
      const starter = tabs.length === 1 && tabs[0].label && isOwnedBlank(tabs[0]) ? tabs[0] : null;
      let page;
      try {
        page = starter ? task.page(starter.label) : await task.newPage();
      } catch (error) {
        if (!starter && /^Page budget reached \(\d+\/\d+\) in space /.test(error?.message ?? "")) {
          writeFileSync(OUT, JSON.stringify({ ok: true, value: { openRefusal: "page_budget" } }));
          return;
        }
        throw error;
      }
      const added = (await task.tabs()).filter(tab => starter ? tab.targetId === starter.targetId : !before.has(tab.targetId));
      if (added.length !== 1) throw new Error("cannot identify the new ego target");
      try {
        await executeState(page, "goto", args);
      } catch (error) {
        if (!takeoverCode(error)) {
          try {
            const owner = (await listTaskSpaces()).find((space) => space.name === SPACE);
            const current = (await task.tabs()).find((tab) => tab.targetId === added[0].targetId);
            if (owner?.ownership === "agent" && isOwnedBlank(current)) await page.close();
          } catch { /* preserve the original navigation failure */ }
        }
        throw error;
      }
      const created = describeTabs(await task.tabs()).filter(({targetId}) => targetId === added[0].targetId);
      if (created.length !== 1) throw new Error("cannot identify the new ego target");
      value = created[0];
    } else {
      const page = await resolvePage(task, args.targetId);
      value = await executeState(page, state, args);
    }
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
