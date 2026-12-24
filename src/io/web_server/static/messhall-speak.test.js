// Mess-hall speak-aloud pure-helper tests. Run: node src/io/web_server/static/messhall-speak.test.js
"use strict";
const fs = require("fs"), path = require("path"), assert = require("assert");
const html = fs.readFileSync(path.join(__dirname, "index.html"), "utf8");
const m = html.match(/\/\/ ==== VOICE-275-PURE-START ====([\s\S]*?)\/\/ ==== VOICE-275-PURE-END ====/);
assert.ok(m, "pure block not found");
const { messHallNewToSpeak } = new Function(m[1] + "\nreturn { messHallNewToSpeak };")();
const msgs = [{id:1,from:"Radar",text:"a"},{id:2,from:"Vera",text:"b"},{id:3,from:"Rook",text:"c"}];
assert.deepStrictEqual(messHallNewToSpeak(msgs, null, true), [], "first poll replays nothing");
assert.deepStrictEqual(messHallNewToSpeak(msgs, 1, false), [], "off speaks nothing");
assert.deepStrictEqual(messHallNewToSpeak(msgs, 1, true).map(x=>x.id), [2,3]);
assert.deepStrictEqual(messHallNewToSpeak(msgs, 3, true), []);
assert.deepStrictEqual(messHallNewToSpeak(null, 1, true), []);
assert.ok(html.includes("mess-hall-speak-btn"), "button present");
assert.ok(html.includes("helix_messhall_speak"), "saved setting");
assert.ok(html.includes("speakQueue"), "serial queue");
console.log("ok - messhall speak 8 checks");
