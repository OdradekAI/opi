import assert from "node:assert/strict";
import test from "node:test";

import { checkPeer, checkReport } from "./replay_tls_migration.mjs";

test("successful model calls preserve the response callback and stream order", () => {
  const report = {
    trace: [
      { event: "payload", model: "glm-5.3-flash", stream: true, max_tokens: 96 },
      { event: "response", status: 200 },
      ...["start", "text_start", "text_delta", "text_end", "done"].map((event) => ({ event })),
    ],
    stop: "stop", expected_text: true, failure: null, cleanup: true, response_id: "tls-migration",
  };
  checkReport(report, "ok", "rust", true);
  report.trace.splice(1, 1);
  assert.throws(() => checkReport(report, "ok", "rust", true));
});

test("handshake rejection requires one closed connection and zero model requests", () => {
  const peer = { dials: 1, closed: 1, secure: 0, failures: 1, requests: [] };
  checkPeer(peer, "rejected");
  assert.throws(() => checkPeer({ ...peer, closed: 0 }, "rejected"));
  assert.throws(() => checkPeer({ ...peer, requests: [{ method: "POST" }] }, "rejected"));
});

test("empty system roots fail as typed setup before any connection", () => {
  const peer = { dials: 0, closed: 0, secure: 0, failures: 0, requests: [] };
  checkPeer(peer, "setup");
  checkReport({ trace: [], setup: "HostRootsUnavailable" }, "setup", "rust", true);
  assert.throws(() => checkPeer({ ...peer, dials: 1 }, "setup"));
  assert.throws(() => checkReport({ trace: [], setup: "RootDecode" }, "setup", "rust", true));
});
