// Web Push without content: the notification text is fixed in the phone page,
// so the push service learns only that something happened.
const b64 = (bytes) =>
  btoa(String.fromCharCode(...new Uint8Array(bytes)))
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replaceAll("=", "");
const text = (value) => b64(new TextEncoder().encode(JSON.stringify(value)));
const bytes = (value) =>
  Uint8Array.from(atob(value.replaceAll("-", "+").replaceAll("_", "/")), (c) => c.charCodeAt(0));

/** The public half of the VAPID key, as browsers want it. */
export function publicKey(env) {
  const { x, y } = JSON.parse(env.VAPID_PRIVATE_JWK);
  return b64([4, ...bytes(x), ...bytes(y)]);
}

export async function authorization(address, env, origin, now = Date.now()) {
  const { kty, crv, x, y, d } = JSON.parse(env.VAPID_PRIVATE_JWK);
  const algorithm = { name: "ECDSA", namedCurve: "P-256" };
  const key = await crypto.subtle.importKey("jwk", { kty, crv, x, y, d }, algorithm, false, ["sign"]);
  const claims = {
    aud: new URL(address).origin,
    exp: Math.floor(now / 1000) + 3600,
    sub: origin,
  };
  const signed = `${text({ typ: "JWT", alg: "ES256" })}.${text(claims)}`;
  const signature = await crypto.subtle.sign(
    { name: "ECDSA", hash: "SHA-256" },
    key,
    new TextEncoder().encode(signed),
  );
  return `vapid t=${signed}.${b64(signature)}, k=${publicKey(env)}`;
}

/** Returns the push service's status, or 0 when it could not be reached. */
export async function push(address, env, origin, ttl) {
  try {
    const response = await fetch(address, {
      method: "POST",
      redirect: "manual",
      headers: {
        Authorization: await authorization(address, env, origin),
        TTL: String(ttl),
        Urgency: "high",
        Topic: "approval",
      },
    });
    return response.status;
  } catch {
    return 0;
  }
}
