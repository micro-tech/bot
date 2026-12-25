// Chat input history + line-wrap tests. Pure functions are extracted
// verbatim from index.html so tests run against the shipped code.
// Run: node src/io/web_server/static/input-history.test.js
"use strict";
const fs = require("fs");
const path = require("path");
const assert = require("assert");
const html = fs.readFileSync(path.join(__dirname, "index.html"), "utf8");
const m = html.match(
    /\/\/ ==== CHAT-INPUT-HISTORY-PURE-START ====([\s\S]*?)\/\/ ==== CHAT-INPUT-HISTORY-PURE-END ====/
);
assert.ok(m, "pure-function block markers not found");
const api = new Function(
    m[1] +
        "\nreturn { CHAT_HISTORY_CAP, CHAT_HISTORY_SEEDS, chatHistoryNormalize, chatHistoryAdd, chatHistoryNavigate };"
)();
let n = 0;
function check(name, fn) { fn(); n++; console.log("ok - " + name); }

check("seeds are agent names in order", () => {
    assert.deepStrictEqual(api.CHAT_HISTORY_SEEDS, [
        "@Rook", "@Vera", "@Radar", "@Trace", "@Lance", "@Sentinel", "@Ledger",
    ]);
});
check("add dedupes consecutive and caps at 100", () => {
    let h = api.chatHistoryAdd([], "one");
    h = api.chatHistoryAdd(h, "one");
    assert.deepStrictEqual(h, ["one"]);
    for (let i = 0; i < 150; i++) h = api.chatHistoryAdd(h, "cmd" + i);
    assert.strictEqual(h.length, api.CHAT_HISTORY_CAP);
    assert.strictEqual(h[h.length - 1], "cmd149");
});
check("normalize drops junk", () => {
    assert.deepStrictEqual(api.chatHistoryNormalize("nope"), []);
    assert.deepStrictEqual(api.chatHistoryNormalize([" a ", "", 3, null]), [" a "]);
});
check("up: seeds first, then newest to oldest; down restores draft", () => {
    const stored = ["old cmd", "new cmd"];
    let s = { index: -1, draft: "" };
    const seen = [];
    for (let i = 0; i < 9; i++) {
        s = api.chatHistoryNavigate(stored, s, -1, i === 0 ? "my draft" : s.value);
        seen.push(s.value);
    }
    assert.deepStrictEqual(seen, [
        "@Rook", "@Vera", "@Radar", "@Trace", "@Lance", "@Sentinel", "@Ledger",
        "new cmd", "old cmd",
    ]);
    // Extra Up at oldest stays put.
    s = api.chatHistoryNavigate(stored, s, -1, s.value);
    assert.strictEqual(s.value, "old cmd");
    for (let i = 0; i < 9; i++) s = api.chatHistoryNavigate(stored, s, 1, s.value);
    assert.strictEqual(s.index, -1);
    assert.strictEqual(s.value, "my draft");
});
check("wiring: localStorage, arrow keys, record on send", () => {
    assert.ok(html.includes("localStorage.getItem(CHAT_HISTORY_KEY)"));
    assert.ok(html.includes("localStorage.setItem("));
    assert.ok(html.includes('event.key !== "ArrowUp"'));
    assert.ok(html.includes("chatHistoryRecord(text);"));
});
check("chat wraps, no horizontal scroll", () => {
    assert.ok(/#chat-messages \{[^}]*overflow-x: hidden;/.test(html));
    assert.ok(/\.message \{[^}]*white-space: pre-wrap;[^}]*overflow-wrap: anywhere;/.test(html));
});
console.log("\n" + n + " tests passed");
