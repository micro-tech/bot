// Task 342: unit tests for the Mermaid fence splitter used by appendChat.
// The function under test is extracted verbatim from index.html (between
// the MERMAID-PURE markers) so the tests always run against the shipped
// code.
//
// Run: node src/io/web_server/static/mermaid.test.js
"use strict";

const fs = require("fs");
const path = require("path");
const assert = require("assert");

const html = fs.readFileSync(path.join(__dirname, "index.html"), "utf8");
const m = html.match(
    /\/\/ ==== MERMAID-PURE-START ====([\s\S]*?)\/\/ ==== MERMAID-PURE-END ====/
);
assert.ok(m, "pure-function block markers not found in index.html");
const { splitMermaidFences } = new Function(
    m[1] + "\nreturn { splitMermaidFences };"
)();
assert.strictEqual(
    typeof splitMermaidFences,
    "function",
    "splitMermaidFences missing"
);

// Plain text with no fence stays one text segment.
assert.deepStrictEqual(splitMermaidFences("hello world"), [
    { type: "text", content: "hello world" },
]);

// One fence splits into text + mermaid + text.
assert.deepStrictEqual(
    splitMermaidFences(
        "Here is the map:\n```mermaid\ngraph TD\nA-->B\n```\nDone."
    ),
    [
        { type: "text", content: "Here is the map:" },
        { type: "mermaid", content: "graph TD\nA-->B" },
        { type: "text", content: "Done." },
    ]
);

// Two fences in one reply both render.
assert.deepStrictEqual(
    splitMermaidFences("```mermaid\ngraph TD\nA-->B\n```\nbetween\n```mermaid\nflowchart LR\nX-->Y\n```"),
    [
        { type: "mermaid", content: "graph TD\nA-->B" },
        { type: "text", content: "between" },
        { type: "mermaid", content: "flowchart LR\nX-->Y" },
    ]
);

// An unclosed fence is plain text — nothing is lost to the renderer.
// (Two adjacent text segments: the fence open already flushed the text
// before it. They render identically to one joined span.)
assert.deepStrictEqual(
    splitMermaidFences("text\n```mermaid\ngraph TD\nA-->B"),
    [
        { type: "text", content: "text" },
        { type: "text", content: "```mermaid\ngraph TD\nA-->B" },
    ]
);

// Other fences (```json, plain ```) stay plain text.
assert.deepStrictEqual(
    splitMermaidFences('```json\n{"a": 1}\n```'),
    [{ type: "text", content: '```json\n{"a": 1}\n```' }]
);

// An empty fence stays plain text (nothing to render).
assert.deepStrictEqual(splitMermaidFences("```mermaid\n```"), [
    { type: "text", content: "```mermaid\n```" },
]);

// Case-insensitive marker, leading whitespace allowed.
assert.deepStrictEqual(
    splitMermaidFences("  ```Mermaid\nflowchart TD\nA-->B\n```"),
    [{ type: "mermaid", content: "flowchart TD\nA-->B" }]
);

console.log("mermaid.test.js: all splitMermaidFences checks passed");
