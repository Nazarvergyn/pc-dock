const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

function loadDemo() {
  class Element {
    classList = new Set();
    children = [];
    value = "";
    addEventListener() {}
    append(...children) { this.children.push(...children); }
    replaceChildren(...children) { this.children = children; }
    set innerHTML(_) { throw new Error("HTML insertion in a device-controlled view"); }
  }
  const elements = new Map();
  const context = vm.createContext({
    document: {
      getElementById(id) {
        if (!elements.has(id)) elements.set(id, new Element());
        return elements.get(id);
      },
      createElement: () => new Element(),
    },
    location: { search: "" },
    Option: class {
      constructor(text, value) { this.textContent = text; this.value = value; }
    },
  });
  const html = fs.readFileSync(path.join(__dirname, "index.html"), "utf8");
  vm.runInContext(html.split("<script>")[1].split("connectFarm(); connectAuto();")[0], context);
  return { elements, evaluate: (source) => vm.runInContext(source, context) };
}

test("phone and scenario fields are displayed as literal text", async () => {
  const { elements, evaluate } = loadDemo();
  evaluate(`phones.set(1, {phone: 1, state: "ready", transport: "<port>", serial: "<serial>", hint: "<hint>"}); drawPhones()`);
  const [row] = elements.get("phones").children;
  assert.equal(row.children[4].textContent, "<port> <serial>");
  assert.equal(row.children[5].textContent, "<hint>");

  await evaluate(`auto = {request: async () => ({scripts: [{name: "<scenario>", script: 'id"&'}]})}; refreshScripts()`);
  const option = elements.get("scripts").children[1];
  assert.equal(option.textContent, "<scenario>");
  assert.equal(option.value, 'id"&');
});
