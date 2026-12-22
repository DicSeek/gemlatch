import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const runner = new URL("../src/ego_runner.js", import.meta.url).href;

const chat = "https://gemini.google.com/app/test";
const finished = { url: chat, last_user_task_id: "t_abcd", input_ready: true, input_empty: true, reply_count: 1 };

function run({ state = "finish", labels = ["p1"], ownership = "agent", failure = null,
  tabs = labels.map(label => ({ label, targetId: label, openedBy: "agent", url: chat })),
  probe = finished, refreshedProbe = probe, extraArgs = {}, absent = false, navigationFailure = false, openFailure = null, closeAfterRemovalError = false, historyStages = {} } = {}) {
  const directory = mkdtempSync(join(tmpdir(), "gemlatch-ego-release-"));
  try {
    const config = join(directory, "config.json");
    const out = join(directory, "output.json");
    const calls = join(directory, "calls.json");
    writeFileSync(config, JSON.stringify({ state, out, args: { targetId: "p1", taskId: "t_abcd", url: chat, probe: "mock", ...extraArgs } }));
    const script = `
      import { appendFileSync } from "node:fs";
      globalThis.GEMLATCH_STATE = ${JSON.stringify(config)};
      let absent = ${absent};
      let reloaded = false;
      const historyStages = ${JSON.stringify(historyStages)};
      const tabs = ${JSON.stringify(tabs)};
      globalThis.listTaskSpaces = async () => absent ? [] : [
        { name: "GemLatch", ownership: ${JSON.stringify(ownership)} },
      ];
      const record = (value) => appendFileSync(${JSON.stringify(calls)}, JSON.stringify(value) + "\\n");
      globalThis.useTaskSpace = async () => ({
        tabs: async () => tabs,
        page: (label) => {
          record({ page: label });
          return {
            evaluate: async (expression) => {
              const stage = Object.keys(historyStages).find(key => expression.endsWith("(" + key + ") : null") || expression === key);
              if (stage) { record({ history: stage }); return historyStages[stage]; }
              return reloaded ? (${JSON.stringify(refreshedProbe)}) : (${JSON.stringify(probe)});
            },
            reload: async () => { reloaded = true; record({ reload: label }); },
            goto: async (url) => {
              record({ goto: label });
              if (${navigationFailure}) throw new Error("navigation failed");
              tabs.find(tab => tab.label === label).url = url;
            },
            close: async () => {
              record({ close: label });
              const index = tabs.findIndex(tab => tab.label === label);
              if (index >= 0) tabs.splice(index, 1);
              if (${closeAfterRemovalError}) throw new Error("page was closed");
            },
          };
        },
        newPage: async () => {
          record({ page: "new" });
          const error = ${JSON.stringify(openFailure)};
          if (error) throw new Error(error);
          return {};
        },
        finish: async ({ keep }) => {
          record(keep);
          const failure = ${JSON.stringify(failure)};
          if (failure && keep.length > 0) throw new Error(failure);
        },
      });
      globalThis.createTaskSpace = async () => {
        absent = false;
        return useTaskSpace();
      };
      await import(${JSON.stringify(runner)});
    `;
    writeFileSync(calls, "");
    const result = spawnSync(process.execPath, ["--input-type=module", "--eval", script], {
      encoding: "utf8",
      timeout: 5_000,
    });
    assert.ifError(result.error);
    assert.equal(result.stderr, "");
    return {
      status: result.status,
      response: JSON.parse(readFileSync(out, "utf8")),
      calls: readFileSync(calls, "utf8").trim().split("\n").filter(Boolean).map(JSON.parse),
    };
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

test("retains ownership of an unresolved task page", () => {
  assert.deepEqual(run(), {
    status: 0,
    response: { ok: true, value: { released: false, reason: "agent_task_page_retained" } },
    calls: [],
  });
});

test("reports a failed keep without issuing a destructive finish", () => {
  assert.deepEqual(run({ failure: "page label unavailable", tabs: [{ label: "p1", openedBy: "unknown", url: chat }] }), {
    status: 2,
    response: { ok: false, error: "page label unavailable" },
    calls: [["p1"]],
  });
});

test("reports takeover during handback without issuing another finish", () => {
  assert.deepEqual(run({ failure: "USER_IN_CONTROL", tabs: [{ label: "p1", openedBy: "unknown", url: chat }] }), {
    status: 0,
    response: { ok: true, value: { released: false, reason: "user_in_control" } },
    calls: [["p1"]],
  });
});

test("leaves a user-controlled space untouched", () => {
  assert.deepEqual(run({ ownership: "agentDelegatedToUser" }), {
    status: 0,
    response: { ok: true, value: { released: false, reason: "user_in_control" } },
    calls: [],
  });
});

test("ping makes no page and finish closes only agent-owned blanks", () => {
  const labels = ["p2"];
  assert.deepEqual(run({ state: "ping", labels }), {
    status: 0,
    response: { ok: true, value: "pong" },
    calls: [],
  });
  assert.deepEqual(run({ tabs: [
    { label: "p2", targetId: "p2", openedBy: "unknown", url: chat },
    { targetId: "p3", openedBy: "agent", url: "about:blank" },
  ] }), {
    status: 0,
    response: { ok: true, value: { released: true, keep: ["p2"] } },
    calls: [["p2"]],
  });
});

test("reads generation from the exact agent target and leaves other tabs alone", () => {
  const tabs = [
    { label: "p2", targetId: "other", openedBy: "agent", url: chat },
    { label: "p4", targetId: "p1", openedBy: "agent", url: chat },
  ];
  const probe = { ...finished, generating: true };
  assert.deepEqual(run({ state: "inspectTaskTarget", tabs, probe }), {
    status: 0,
    response: { ok: true, value: { generating: true, reason: "generating" } },
    calls: [{ page: "p4" }],
  });
  for (const ownership of ["user", "agentDelegatedToUser"]) {
    const result = run({ state: "inspectTaskTarget", tabs, ownership, probe });
    assert.equal(result.response.value.generating, null);
    assert.deepEqual(result.calls, []);
  }
});

test("watches a bound tab before its chat URL is known and reports page transitions", () => {
  const tabs = [
    { label: "p4", targetId: "p1", openedBy: "agent", url: chat },
    { label: "p1", targetId: "other", openedBy: "agent", url: chat },
  ];
  const watch = { state: "inspectTaskTarget", tabs, extraArgs: { watch: true, url: null } };
  for (const [probe, reason] of [
    [{ ...finished, generating: true }, "generating"],
    [{ ...finished, approval_card_visible: true }, "approval_visible"],
    [{ ...finished, captcha_required: true }, "verification_required"],
    [{ ...finished, rate_limited: true }, "rate_limited"],
    [{ ...finished, response_activity: { turn_complete: true } }, "turn_complete"],
    [{ ...finished, response_activity: { tool_limit: true } }, "tool_limit"],
    [finished, "idle"],
  ]) {
    const result = run({ ...watch, probe });
    assert.equal(result.response.value.reason, reason);
    assert.equal(result.response.value.chat_url, chat);
    assert.deepEqual(result.calls, [{ page: "p4" }]);
  }
  const notification = run({ ...watch, probe: { ...finished, browser_notification: "matched" } });
  assert.equal(notification.response.value.browser_notification, "matched");
  assert.equal(notification.response.value.reason, "idle");
  const reused = run({ ...watch, probe: { ...finished, last_user_task_id: "t_efab" } });
  assert.deepEqual(reused.response.value, { generating: null, reason: "task_target_mismatch" });
  const otherUrl = run({ ...watch, extraArgs: { watch: true, url: chat + "-old" } });
  assert.deepEqual(otherUrl.calls, []);
  const localized = run({ ...watch, extraArgs: { watch: true, url: chat + "?hl=zh-CN" } });
  assert.equal(localized.response.value.chat_url, chat);
  const takeover = run({ ...watch, ownership: "agentDelegatedToUser" });
  assert.equal(takeover.response.value.reason, "user_in_control");
  assert.deepEqual(takeover.calls, []);
});

test("closes only the completed task in a space with other task and user pages", () => {
  const tabs = [
    { label: "p4", targetId: "p1", openedBy: "agent", url: chat },
    { label: "p2", targetId: "p2", openedBy: "agent", url: chat },
    { label: "p3", targetId: "p3", openedBy: "unknown", url: chat },
  ];
  const result = run({ state: "closeFinished", tabs });
  assert.deepEqual(result.calls, [{ page: "p4" }, { close: "p4" }]);
  assert.equal(result.response.value.closed, true);
  assert.equal(result.response.value.remainingTabs, 2);
  assert.equal(result.response.value.historyDeleted, false);
});

test("opted-in history cleanup confirms the exact chat before closing its page", () => {
  const historyCleanup = {
    find_item: "find", click_actions: "actions", click_delete_button: "remove",
    find_dialog: "dialog", click_confirm: "confirm", check_gone: "gone",
  };
  const historyStages = {
    find: JSON.stringify({ state: "found" }), actions: "ok", remove: true,
    dialog: JSON.stringify({ has_confirm: true }), confirm: true, gone: true,
  };
  const options = { state: "closeFinished", extraArgs: { historyCleanup }, historyStages };
  const result = run(options);
  assert.equal(result.response.value.historyDeleted, true);
  assert.deepEqual(result.calls.slice(-3), [{ history: "confirm" }, { history: "gone" }, { close: "p1" }]);
  const refused = run({ ...options, historyStages: { ...historyStages, confirm: false } });
  assert.equal(refused.response.value.reason, "history_delete_dialog_unconfirmed");
  assert.ok(refused.calls.every(call => !call.close));
  const reused = run({ ...options, labels: ["p1", "p2"] });
  assert.equal(reused.response.value.reason, "target_or_owner_changed");
  assert.ok(reused.calls.every(call => !call.history && !call.close));
});

test("manual close, takeover, reused conversation and generation preserve pages", () => {
  for (const options of [
    { labels: [] }, { ownership: "agentDelegatedToUser" },
    { probe: { ...finished, last_user_task_id: "t_ffff" } },
    { probe: { ...finished, generating: true } },
    { probe: { ...finished, input_empty: false } },
    { probe: { ...finished, captcha_required: true } },
    { probe: { ...finished, approval_card_visible: true } },
    { tabs: [{ label: "p1", targetId: "p1", url: chat, openedBy: "unknown" }] },
  ]) {
    const result = run({ state: "closeFinished", ...options });
    assert.equal(result.response.value.closed, false);
    assert.ok(result.calls.every(call => !call.close));
  }
});

test("terminal approval closes its exact page without clicking the card", () => {
  const probe = { ...finished, approval_card_visible: true, reply_count: 0 };
  const options = { state: "closeFinished", probe, extraArgs: { terminalApproval: true } };
  assert.deepEqual(run(options).calls, [{ page: "p1" }, { close: "p1" }]);
  for (const protection of [
    { ownership: "agentDelegatedToUser" },
    { probe: { ...probe, generating: true } },
    { probe: { ...probe, input_empty: false } },
    { probe: { ...probe, captcha_required: true } },
  ]) {
    const result = run({ ...options, ...protection });
    assert.equal(result.response.value.closed, false);
    assert.ok(result.calls.every(call => !call.close));
  }
});

test("new space reuses its starter blank and cleans it if navigation fails", () => {
  const tabs = [{ label: "p1", targetId: "p1", openedBy: "agent", url: "chrome://newtab/" }];
  const result = run({ state: "open", tabs, absent: true });
  assert.deepEqual(result.calls, [{ page: "p1" }, { goto: "p1" }]);
  assert.equal(result.response.value.url, chat);
  assert.deepEqual(run({ state: "open", tabs }).calls, [{ page: "p1" }, { goto: "p1" }]);
  const failure = run({ state: "open", tabs, absent: true, navigationFailure: true });
  assert.deepEqual(failure.calls, [{ page: "p1" }, { goto: "p1" }, { close: "p1" }]);
  assert.match(failure.response.error, /navigation failed/);
});

test("opening reports a definitive page-budget refusal before navigation", () => {
  const limited = run({ state: "open", openFailure: 'Page budget reached (8/8) in space "GemLatch".' });
  assert.deepEqual(limited.response, { ok: true, value: { openRefusal: "page_budget" } });
  assert.deepEqual(limited.calls, [{ page: "new" }]);
  const unknown = run({ state: "open", openFailure: "connection timed out" });
  assert.equal(unknown.response.ok, false);
});

test("close succeeds when ego reports an error after the exact target disappears", () => {
  const result = run({ state: "closeFinished", closeAfterRemovalError: true });
  assert.equal(result.response.value.closed, true);
  assert.equal(result.response.value.remainingTabs, 0);
});

test("an empty query placeholder preserves the preceding task marker", () => {
  const source = readFileSync(new URL("../src/gemini_probe.js", import.meta.url), "utf8");
  const marker = new Function(source + "\nreturn lastTaskPromptId")();
  const message = (innerText, attachment = false) => ({
    innerText, querySelector: () => attachment, querySelectorAll: () => [],
  });
  assert.equal(marker([message('task_id="t_abcd"'), message("")]), "t_abcd");
  assert.equal(marker([message('task_id="t_abcd"'), message("", true)]), null);
  assert.equal(marker([message('task_id="t_abcd"'), message("A new request")]), null);
});

test("quota returns the refreshed document and leaves a non-quota page unchanged", () => {
  const result = run({
    state: "readQuota",
    probe: { timeOrigin: 100, lines: ["已使用 27%"] },
    refreshedProbe: { timeOrigin: 200, lines: ["已使用 29%"] },
  });
  assert.deepEqual(result.calls, [{ page: "p1" }, { reload: "p1" }]);
  assert.equal(result.response.value.refreshed, true);
  assert.deepEqual(result.response.value.lines, ["已使用 29%"]);
  const other = run({ state: "readQuota", probe: null });
  assert.deepEqual(other.calls, [{ page: "p1" }]);
  assert.equal(other.response.value, null);
});


test("late reply inspection never closes and changed reply is preserved", () => {
  const probe = { ...finished, last_reply: "preserved" };
  const inspect = run({ state: "closeFinished", probe, extraArgs: { inspectOnly: true } });
  assert.deepEqual(inspect.response.value, { closed: false, reason: "reply_ready", reply: "preserved" });
  assert.deepEqual(inspect.calls, [{ page: "p1" }]);
  const changed = run({ state: "closeFinished", probe, extraArgs: { expectedReply: "older" } });
  assert.equal(changed.response.value.reason, "reply_changed");
  assert.deepEqual(changed.calls, [{ page: "p1" }]);
  const matched = run({ state: "closeFinished", probe, extraArgs: { expectedReply: "preserved" } });
  assert.equal(matched.response.value.closed, true);
});


test("slot review never discards a retained target, but releases an empty owned space", () => {
  assert.deepEqual(run({ state: "inspectSlot" }).response.value, { gone: false });
  assert.deepEqual(run({ state: "inspectSlot", ownership: "agentDelegatedToUser" }).calls, []);
  const blank = { targetId: "p3", openedBy: "agent", url: "about:blank" };
  const result = run({ state: "inspectSlot", tabs: [blank], extraArgs: { targetId: null } });
  assert.deepEqual(result.response.value, { gone: true });
  assert.deepEqual(result.calls, [[]]);
});

test("busy spaces can release a missing exact target without touching sibling pages", () => {
  const active = { targetId: "p2", label: "p2", openedBy: "agent", url: chat };
  const blank = { targetId: "p3", label: "p3", openedBy: "agent", url: "about:blank" };
  const observe = (tabs, targetId = "p1") => run({
    state: "inspectSlot", tabs, extraArgs: { targetId, inspectOnly: true },
  });
  assert.deepEqual(observe([active]).response.value, { gone: true });
  assert.deepEqual(observe([active]).calls, []);
  assert.deepEqual(observe([active], "p2").response.value, { gone: false });
  assert.deepEqual(observe([active, blank]).response.value, { gone: true });
  assert.deepEqual(observe([active, blank]).calls, []);
});

test("a never-sent task releases a slot for another chat without closing that chat", () => {
  for (const targetId of ["p1", null]) {
    const args = { state: "inspectSlot", extraArgs: { targetId, inspectOnly: true, unsubmittedTask: "t_abcd" } };
    const different = run({ ...args, probe: { ...finished, last_user_task_id: "t_other" } });
    assert.deepEqual(different.response.value, { gone: true });
    assert.deepEqual(different.calls, [{ page: "p1" }]);
    assert.deepEqual(run(args).response.value, { gone: false });
    assert.deepEqual(run({ ...args, probe: { ...finished, last_user_task_id: null } }).response.value, { gone: false });
    assert.deepEqual(run({ ...args, ownership: "agentDelegatedToUser" }).calls, []);
  }
});

test("unbound reservations reconcile only when every agent page belongs to a known sibling", () => {
  const sibling = { targetId: "p2", label: "p2", openedBy: "agent", url: chat };
  const unknown = { targetId: "p3", label: "p3", openedBy: "agent", url: chat };
  const inspect = (tabs, ownership = "agent") => run({
    state: "inspectSlot", tabs, ownership, extraArgs: { targetId: null, inspectOnly: true, siblingTargets: ["p2"] },
  });
  assert.deepEqual(inspect([sibling]).response.value, { gone: true });
  assert.deepEqual(inspect([sibling]).calls, []);
  assert.deepEqual(inspect([sibling, unknown]).response.value, { gone: false });
  assert.deepEqual(inspect([{ ...unknown, url: "about:blank" }]).response.value, { gone: false });
  assert.deepEqual(inspect([sibling], "agentDelegatedToUser").response.value, { gone: false });
});
