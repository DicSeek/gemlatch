import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const runner = new URL("../src/ego_runner.js", import.meta.url).href;

function run({ state = "finish", labels = ["p1"], ownership = "agent", failure = null } = {}) {
  const directory = mkdtempSync(join(tmpdir(), "gemlatch-ego-release-"));
  try {
    const config = join(directory, "config.json");
    const out = join(directory, "output.json");
    const calls = join(directory, "calls.json");
    writeFileSync(config, JSON.stringify({ state, out, args: { keep: ["p1"] } }));
    const script = `
      import { appendFileSync } from "node:fs";
      globalThis.GEMLATCH_STATE = ${JSON.stringify(config)};
      globalThis.listTaskSpaces = async () => [
        { name: "GemLatch", ownership: ${JSON.stringify(ownership)} },
      ];
      const record = (value) => appendFileSync(${JSON.stringify(calls)}, JSON.stringify(value) + "\\n");
      globalThis.useTaskSpace = async () => ({
        tabs: async () => ${JSON.stringify(labels)}.map((label) => ({ label })),
        page: (label) => {
          record({ page: label });
          return {};
        },
        newPage: async () => {
          record({ page: "new" });
          return {};
        },
        finish: async ({ keep }) => {
          record(keep);
          const failure = ${JSON.stringify(failure)};
          if (failure && keep.length > 0) throw new Error(failure);
        },
      });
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

test("hands back the working page", () => {
  assert.deepEqual(run(), {
    status: 0,
    response: { ok: true, value: { released: true, keep: ["p1"] } },
    calls: [["p1"]],
  });
});

test("reports a failed keep without issuing a destructive finish", () => {
  assert.deepEqual(run({ failure: "page label unavailable" }), {
    status: 2,
    response: { ok: false, error: "page label unavailable" },
    calls: [["p1"]],
  });
});

test("reports takeover during handback without issuing another finish", () => {
  assert.deepEqual(run({ failure: "USER_IN_CONTROL" }), {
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

test("reuses and keeps the only page when its label changed", () => {
  const labels = ["p2"];
  assert.deepEqual(run({ state: "ping", labels }), {
    status: 0,
    response: { ok: true, value: "pong" },
    calls: [{ page: "p2" }],
  });
  assert.deepEqual(run({ labels }), {
    status: 0,
    response: { ok: true, value: { released: true, keep: ["p2"] } },
    calls: [["p2"]],
  });
});

test("fails closed when several tabs could be the working page", () => {
  for (const state of ["ping", "finish"]) {
    const result = run({ state, labels: ["p2", "p3"] });
    assert.equal(result.status, 2);
    assert.match(result.response.error, /cannot identify the GemLatch working page/);
    assert.deepEqual(result.calls, []);
  }
});

test("creates a page only for an empty task space", () => {
  const result = run({ state: "ping", labels: [] });
  assert.equal(result.status, 0);
  assert.deepEqual(result.calls, [{ page: "new" }]);
});
