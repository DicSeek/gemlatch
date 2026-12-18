import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const runner = new URL("../src/ego_runner.js", import.meta.url).href;

function finish({ ownership = "agent", failure = null } = {}) {
  const directory = mkdtempSync(join(tmpdir(), "gemlatch-ego-release-"));
  try {
    const config = join(directory, "config.json");
    const out = join(directory, "output.json");
    const calls = join(directory, "calls.json");
    writeFileSync(config, JSON.stringify({ state: "finish", out, args: { keep: ["p1"] } }));
    const script = `
      import { appendFileSync } from "node:fs";
      globalThis.GEMLATCH_STATE = ${JSON.stringify(config)};
      globalThis.listTaskSpaces = async () => [
        { name: "GemLatch", ownership: ${JSON.stringify(ownership)} },
      ];
      globalThis.useTaskSpace = async () => ({
        finish: async ({ keep }) => {
          appendFileSync(${JSON.stringify(calls)}, JSON.stringify(keep) + "\\n");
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
  assert.deepEqual(finish(), {
    status: 0,
    response: { ok: true, value: { released: true, keep: ["p1"] } },
    calls: [["p1"]],
  });
});

test("reports a failed keep without issuing a destructive finish", () => {
  assert.deepEqual(finish({ failure: "page label unavailable" }), {
    status: 2,
    response: { ok: false, error: "page label unavailable" },
    calls: [["p1"]],
  });
});

test("reports takeover during handback without issuing another finish", () => {
  assert.deepEqual(finish({ failure: "USER_IN_CONTROL" }), {
    status: 0,
    response: { ok: true, value: { released: false, reason: "user_in_control" } },
    calls: [["p1"]],
  });
});

test("leaves a user-controlled space untouched", () => {
  assert.deepEqual(finish({ ownership: "agentDelegatedToUser" }), {
    status: 0,
    response: { ok: true, value: { released: false, reason: "user_in_control" } },
    calls: [],
  });
});
