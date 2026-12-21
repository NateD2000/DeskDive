// Carries sealed messages between the computer and one phone. It cannot read
// them, and the computer checks every answer itself, so the worst this code can
// do is lose or delay one.
import { push, publicKey } from "./push.js";

const MAX_BODY = 256 * 1024;
const MAX_AGE_MS = 11 * 60 * 1000;
// The only services browsers hand out push addresses for.
const PUSH_HOSTS = [
  "fcm.googleapis.com",
  "updates.push.services.mozilla.com",
  "web.push.apple.com",
];

const reply = (status, body = {}) =>
  Response.json(body, { status, headers: { "Cache-Control": "no-store" } });

const hex = (buffer) =>
  [...new Uint8Array(buffer)].map((b) => b.toString(16).padStart(2, "0")).join("");

const hash = async (text) =>
  hex(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text)));

const isText = (value, max) =>
  typeof value === "string" && value.length > 0 && value.length <= max;

/** Hashes are compared, so timing says nothing about the token. */
async function who(request, storage, env) {
  const token = (request.headers.get("Authorization") ?? "").replace(/^Bearer /, "");
  if (token.length < 32) return null;
  const given = await hash(token);
  if (isText(env.DEVICE_TOKEN, 200) && given === (await hash(env.DEVICE_TOKEN))) return "computer";
  return given === (await storage.get("phone")) ? "phone" : null;
}

async function body(request) {
  if (Number(request.headers.get("Content-Length") ?? 0) > MAX_BODY) return null;
  const text = await request.text();
  if (text.length > MAX_BODY) return null;
  try {
    const value = JSON.parse(text || "{}");
    return value && typeof value === "object" ? value : null;
  } catch {
    return null;
  }
}

/** The open request, or nothing once it is too old. */
async function open(storage, now) {
  const request = await storage.get("request");
  if (request && request.expires > now) return request;
  if (request) await storage.delete("request");
  return null;
}

const COMPUTER = {
  // A new phone. Whatever the old one could do ends here.
  async "POST /v1/enroll"({ data, storage }) {
    if (!/^[0-9a-f]{64}$/.test(data.phone ?? "")) return reply(400);
    await storage.deleteAll();
    await storage.put("phone", data.phone);
    return reply(200);
  },
  async "POST /v1/revoke"({ storage }) {
    await storage.deleteAll();
    return reply(200);
  },
  async "POST /v1/request"({ data, storage, env, now, send, url }) {
    const expires = Number(data.expires);
    if (!isText(data.id, 64) || !isText(data.sealed, MAX_BODY)) return reply(400);
    if (!(expires > now && expires <= now + MAX_AGE_MS)) return reply(400);
    await storage.delete("answer");
    await storage.put("request", { id: data.id, sealed: data.sealed, expires });
    const address = await storage.get("push");
    if (!address) return reply(200, { pushed: false });
    // A phone that gets no push can still open the page.
    const status = await send(address, env, url.origin, Math.ceil((expires - now) / 1000));
    if (status === 404 || status === 410) await storage.delete("push");
    return reply(200, { pushed: status >= 200 && status < 300 });
  },
  // Readable once.
  async "GET /v1/answer"({ url, storage }) {
    const answer = await storage.get("answer");
    if (!answer || answer.id !== url.searchParams.get("id")) return reply(404);
    await storage.delete("answer");
    return reply(200, { sealed: answer.sealed });
  },
  async "POST /v1/cancel"({ data, storage }) {
    for (const key of ["request", "answer"]) {
      if ((await storage.get(key))?.id === data.id) await storage.delete(key);
    }
    return reply(200);
  },
};

const PHONE = {
  async "GET /v1/request"({ storage, now }) {
    const request = await open(storage, now);
    return request ? reply(200, request) : reply(404);
  },
  async "POST /v1/answer"({ data, storage, now }) {
    const request = await open(storage, now);
    if (!isText(data.sealed, MAX_BODY)) return reply(400);
    if (!request || request.id !== data.id) return reply(409);
    await storage.delete("request");
    await storage.put("answer", { id: data.id, sealed: data.sealed });
    return reply(200);
  },
  async "GET /v1/push"({ env }) {
    return reply(200, { key: publicKey(env) });
  },
  async "POST /v1/push"({ data, storage }) {
    if (!isText(data.endpoint, 2048) || !URL.canParse(data.endpoint)) return reply(400);
    const address = new URL(data.endpoint);
    if (address.protocol !== "https:" || address.port || !PUSH_HOSTS.includes(address.hostname)) {
      return reply(400);
    }
    await storage.put("push", address.href);
    return reply(200);
  },
};

export async function handle(request, storage, env, now = Date.now(), send = push) {
  const url = new URL(request.url);
  const caller = await who(request, storage, env);
  if (!caller) return reply(401);
  const routes = caller === "computer" ? COMPUTER : PHONE;
  const name = `${request.method} ${url.pathname}`;
  if (!Object.hasOwn(routes, name)) return reply(404);
  const data = request.method === "POST" ? await body(request) : {};
  if (!data) return reply(400);
  return routes[name]({ data, storage, env, now, send, url });
}
