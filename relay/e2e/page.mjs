// Runs the real page in Edge or Chrome with a virtual passkey, against the real
// relay code: node e2e/page.mjs <browser.exe> <empty profile folder>
// Prints a request, passkey and answer that src/remote/verify.rs is tested with.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { handle } from "../src/relay.js";
import { importKey, open, seal, toText } from "../public/seal.js";

const [browser, profile] = process.argv.slice(2);
const COMPUTER = "c".repeat(43);
const PHONE = "p".repeat(43);
const DEVICE = "test";
const raw = new Uint8Array(32).fill(7);
const key = await importKey(raw);

const map = new Map();
const storage = {
  get: async (k) => structuredClone(map.get(k)),
  put: async (k, v) => void map.set(k, structuredClone(v)),
  delete: async (k) => map.delete(k),
  deleteAll: async () => map.clear(),
};
const pair = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign"]);
const jwk = JSON.stringify(await crypto.subtle.exportKey("jwk", pair.privateKey));
const env = { DEVICE_TOKEN: COMPUTER, VAPID_PRIVATE_JWK: jwk };
const headers = Object.fromEntries(
  readFileSync(new URL("../public/_headers", import.meta.url), "utf8")
    .split("\n")
    .filter((line) => line.startsWith("  ") && !line.includes("Strict-Transport"))
    .map((line) => line.trim().split(/: (.*)/s).slice(0, 2)),
);
const types = { js: "text/javascript", css: "text/css", png: "image/png", html: "text/html" };

const server = createServer(async (req, res) => {
  const url = `http://localhost:${server.address().port}${req.url}`;
  if (req.url.startsWith("/v1/")) {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = req.method === "POST" ? Buffer.concat(chunks) : undefined;
    const answer = await handle(new Request(url, { method: req.method, headers: req.headers, body }), storage, env);
    res.writeHead(answer.status, { "Content-Type": "application/json" });
    return res.end(await answer.text());
  }
  const name = req.url === "/" ? "index.html" : req.url.slice(1);
  try {
    const file = readFileSync(new URL(`../public/${name}`, import.meta.url));
    res.writeHead(200, { ...headers, "Content-Type": types[name.split(".").pop()] ?? "application/json" });
    res.end(file);
  } catch {
    res.writeHead(404).end();
  }
});
await new Promise((ready) => server.listen(0, "localhost", ready));
const site = `http://localhost:${server.address().port}`;

const computer = async (method, path, data) => {
  const response = await fetch(site + path, {
    method,
    headers: { Authorization: `Bearer ${COMPUTER}` },
    body: data && JSON.stringify(data),
  });
  return { status: response.status, data: await response.json() };
};
const ask = async (id, request) => {
  const sealed = await seal(key, "request", DEVICE, request);
  await computer("POST", "/v1/request", { id, sealed, expires: Date.now() + 600_000 });
  return sealed;
};
const until = async (what, test) => {
  for (let i = 0; i < 100; i++) {
    const value = await test();
    if (value) return value;
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error(`Timed out: ${what}`);
};
const answered = (id) =>
  until(`answer ${id}`, async () => {
    const { status, data } = await computer("GET", `/v1/answer?id=${id}`);
    return status === 200 && open(key, "answer", DEVICE, data.sealed);
  });

const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(PHONE));
await computer("POST", "/v1/enroll", { phone: Buffer.from(digest).toString("hex") });

const child = spawn(browser, [
  "--headless=new",
  "--remote-debugging-port=0",
  `--user-data-dir=${profile}`,
  "--no-first-run",
  "about:blank",
]);
try {
  const debug = await new Promise((resolve, reject) => {
    let log = "";
    child.on("exit", () => reject(new Error("The browser closed")));
    child.stderr.on("data", (data) => {
      log += data;
      const found = log.match(/ws:\/\/[^/]+/);
      if (found) resolve(found[0].replace("ws:", "http:"));
    });
  });
  const page = await (await fetch(`${debug}/json/new?about:blank`, { method: "PUT" })).json();
  const socket = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((ready) => (socket.onopen = ready));
  const waiting = new Map();
  const problems = [];
  socket.onmessage = ({ data }) => {
    const message = JSON.parse(data);
    if (message.id) waiting.get(message.id)(message);
    if (message.method === "Runtime.exceptionThrown") problems.push(message.params.exceptionDetails.text);
    if (message.method === "Log.entryAdded" && /Content Security|Refused/.test(message.params.entry.text)) {
      problems.push(message.params.entry.text);
    }
  };
  let count = 0;
  const cdp = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const id = ++count;
      setTimeout(() => reject(new Error(`No reply to ${method}`)), 15_000).unref();
      waiting.set(id, (m) => (m.error ? reject(new Error(m.error.message)) : resolve(m.result)));
      socket.send(JSON.stringify({ id, method, params }));
    });
  const run = async (expression) =>
    (await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true, userGesture: true }))
      .result.value;
  const title = (text) =>
    until(text, async () => (await run("document.getElementById('title').textContent")) === text);
  const press = (id) => run(`document.getElementById('${id}').click()`);

  await cdp("Page.enable");
  await cdp("Runtime.enable");
  await cdp("Log.enable");
  await cdp("WebAuthn.enable");
  await cdp("WebAuthn.addVirtualAuthenticator", {
    options: {
      protocol: "ctap2",
      transport: "internal",
      hasResidentKey: true,
      hasUserVerification: true,
      isUserVerified: true,
      automaticPresenceSimulation: true,
    },
  });

  await ask("enroll", { kind: "enroll" });
  await cdp("Page.navigate", { url: `${site}/#enroll.${DEVICE}.${PHONE}.${toText(raw)}` });
  await title("Use this phone to approve");
  assert.equal(await run("location.hash"), "", "the key stays out of the address bar");
  await press("yes");
  const { kind, passkey } = await answered("enroll");
  assert.equal(kind, "enrolled");

  const image = (await cdp("Page.captureScreenshot", { format: "jpeg", quality: 40 })).data;
  const nonce = toText(new Uint8Array(32).fill(5));
  // From a fresh load, so what was stored on the phone is what works.
  await cdp("Page.reload");
  await title("Nothing to approve");
  const sealed = await ask("a", {
    kind: "approve",
    nonce,
    action: "Click <b>Send</b>",
    app: "Slack",
    image: image.replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", ""),
  });
  await title("Click <b>Send</b>");
  await until("picture", () => run("document.getElementById('picture').naturalWidth > 0"));
  if (process.env.SHOT) {
    const { writeFileSync } = await import("node:fs");
    await cdp("Emulation.setDeviceMetricsOverride", { width: 412, height: 900, deviceScaleFactor: 2, mobile: true });
    writeFileSync(process.env.SHOT, (await cdp("Page.captureScreenshot")).data, "base64");
  }
  await press("yes");
  const approved = await answered("a");
  assert.equal(approved.kind, "approve");

  await ask("b", { kind: "approve", nonce, action: "Click Submit", app: "Slack" });
  await title("Click Submit");
  await press("no");
  assert.deepEqual(await answered("b"), { kind: "deny" });

  await ask("c", { kind: "approve", nonce, action: "Click Publish", app: "Slack" });
  await title("Click Publish");
  await computer("POST", "/v1/cancel", { id: "c" });
  await title("Nothing to approve");

  await computer("POST", "/v1/revoke");
  await title("This phone is no longer set up");
  assert.deepEqual(problems, []);

  console.log(JSON.stringify({ site, nonce, passkey, assertion: approved.assertion }));
  console.log("page ok");
} finally {
  child.kill();
}
process.exit(process.exitCode);