import assert from "node:assert/strict";
import { test } from "node:test";
import { handle } from "../src/relay.js";
import { authorization, publicKey } from "../src/push.js";

const COMPUTER = "c".repeat(43);
const PHONE = "p".repeat(43);
const NOW = 1_800_000_000_000;

const sha = async (text) =>
  Buffer.from(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text))).toString("hex");

async function vapid() {
  const pair = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, [
    "sign",
    "verify",
  ]);
  const jwk = JSON.stringify(await crypto.subtle.exportKey("jwk", pair.privateKey));
  return { env: { DEVICE_TOKEN: COMPUTER, VAPID_PRIVATE_JWK: jwk }, key: pair.publicKey };
}

async function relay() {
  const map = new Map();
  const storage = {
    get: async (key) => structuredClone(map.get(key)),
    put: async (key, value) => void map.set(key, structuredClone(value)),
    delete: async (key) => map.delete(key),
    deleteAll: async () => map.clear(),
  };
  const { env } = await vapid();
  const pushes = [];
  const it = { now: NOW, pushStatus: 201, pushes };
  it.call = async (token, method, path, data) => {
    const request = new Request(`https://approve.example.com${path}`, {
      method,
      headers: token ? { Authorization: `Bearer ${token}` } : {},
      body: data && (typeof data === "string" ? data : JSON.stringify(data)),
    });
    const send = async (address) => (pushes.push(address), it.pushStatus);
    const response = await handle(request, storage, env, it.now, send);
    return { status: response.status, data: await response.json() };
  };
  const enrolled = await it.call(COMPUTER, "POST", "/v1/enroll", { phone: await sha(PHONE) });
  assert.equal(enrolled.status, 200);
  return it;
}

const ask = (id, sealed = "x") => ({ id, sealed, expires: NOW + 600_000 });

test("wrong or missing tokens get nothing, and each side only its own calls", async () => {
  const it = await relay();
  for (const token of [null, "short", "w".repeat(43)]) {
    assert.equal((await it.call(token, "GET", "/v1/request")).status, 401);
  }
  assert.equal((await it.call(PHONE, "POST", "/v1/request", ask("1"))).status, 404);
  assert.equal((await it.call(PHONE, "POST", "/v1/enroll", { phone: "0".repeat(64) })).status, 404);
  assert.equal((await it.call(COMPUTER, "POST", "/v1/push", {})).status, 404);
  assert.equal((await it.call(PHONE, "GET", "/v1/constructor")).status, 404);
});

test("the newest request replaces the last, and its answer reads once", async () => {
  const it = await relay();
  await it.call(COMPUTER, "POST", "/v1/request", ask("1", "one"));
  await it.call(COMPUTER, "POST", "/v1/request", ask("2", "two"));
  assert.equal((await it.call(PHONE, "GET", "/v1/request")).data.sealed, "two");
  assert.equal((await it.call(PHONE, "POST", "/v1/answer", { id: "1", sealed: "a" })).status, 409);
  assert.equal((await it.call(PHONE, "POST", "/v1/answer", { id: "2", sealed: "a" })).status, 200);
  assert.equal((await it.call(PHONE, "POST", "/v1/answer", { id: "2", sealed: "b" })).status, 409);
  assert.equal((await it.call(COMPUTER, "GET", "/v1/answer?id=1")).status, 404);
  assert.deepEqual((await it.call(COMPUTER, "GET", "/v1/answer?id=2")).data, { sealed: "a" });
  assert.equal((await it.call(COMPUTER, "GET", "/v1/answer?id=2")).status, 404);
});

test("cancelled, old and oversized requests are gone", async () => {
  const it = await relay();
  await it.call(COMPUTER, "POST", "/v1/request", ask("1"));
  await it.call(COMPUTER, "POST", "/v1/cancel", { id: "1" });
  assert.equal((await it.call(PHONE, "GET", "/v1/request")).status, 404);
  await it.call(COMPUTER, "POST", "/v1/request", ask("2"));
  it.now = NOW + 600_001;
  assert.equal((await it.call(PHONE, "GET", "/v1/request")).status, 404);
  assert.equal((await it.call(PHONE, "POST", "/v1/answer", { id: "2", sealed: "a" })).status, 409);
  it.now = NOW;
  const late = { ...ask("3"), expires: NOW + 3_600_000 };
  assert.equal((await it.call(COMPUTER, "POST", "/v1/request", late)).status, 400);
  const big = ask("3", "x".repeat(300_000));
  assert.equal((await it.call(COMPUTER, "POST", "/v1/request", big)).status, 400);
  assert.equal((await it.call(COMPUTER, "POST", "/v1/request", "not json")).status, 400);
});

test("a new phone or a revoke ends the old one", async () => {
  const it = await relay();
  await it.call(COMPUTER, "POST", "/v1/enroll", { phone: await sha("n".repeat(43)) });
  assert.equal((await it.call(PHONE, "GET", "/v1/request")).status, 401);
  assert.equal((await it.call("n".repeat(43), "GET", "/v1/request")).status, 404);
  await it.call(COMPUTER, "POST", "/v1/revoke");
  assert.equal((await it.call("n".repeat(43), "GET", "/v1/request")).status, 401);
});

test("pushes go only to push services, and a dead address is dropped", async () => {
  const it = await relay();
  for (const endpoint of [
    "https://evil.example.com/x",
    "http://fcm.googleapis.com/x",
    "https://fcm.googleapis.com.evil.com/x",
    "https://fcm.googleapis.com:8443/x",
    "nonsense",
    7,
  ]) {
    assert.equal((await it.call(PHONE, "POST", "/v1/push", { endpoint })).status, 400);
  }
  const endpoint = "https://fcm.googleapis.com/fcm/send/abc";
  assert.equal((await it.call(PHONE, "POST", "/v1/push", { endpoint })).status, 200);
  assert.equal((await it.call(COMPUTER, "POST", "/v1/request", ask("1"))).data.pushed, true);
  it.pushStatus = 410;
  assert.equal((await it.call(COMPUTER, "POST", "/v1/request", ask("2"))).data.pushed, false);
  await it.call(COMPUTER, "POST", "/v1/request", ask("3"));
  assert.deepEqual(it.pushes, [endpoint, endpoint]);
});

test("the push signature checks out against the published key", async () => {
  const { env, key } = await vapid();
  const header = await authorization("https://fcm.googleapis.com/x", env, "https://a.example", NOW);
  const [, head, claims, signature, shown] = header.match(/^vapid t=(.+)\.(.+)\.(.+), k=(.+)$/);
  assert.equal(shown, publicKey(env));
  const raw = Buffer.from(await crypto.subtle.exportKey("raw", key)).toString("base64url");
  assert.equal(shown, raw);
  const good = await crypto.subtle.verify(
    { name: "ECDSA", hash: "SHA-256" },
    key,
    Buffer.from(signature, "base64url"),
    new TextEncoder().encode(`${head}.${claims}`),
  );
  assert.ok(good);
  const { aud, sub, exp } = JSON.parse(Buffer.from(claims, "base64url"));
  assert.deepEqual([aud, sub], ["https://fcm.googleapis.com", "https://a.example"]);
  assert.equal(exp, NOW / 1000 + 3600);
});
