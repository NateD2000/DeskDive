// The same sealing as src/remote/seal.rs and challenge as src/remote/verify.rs.
const utf8 = new TextEncoder();

export const toText = (data) =>
  btoa(Array.from(new Uint8Array(data), (b) => String.fromCharCode(b)).join(""))
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replaceAll("=", "");
export const toBytes = (text) =>
  Uint8Array.from(atob(text.replaceAll("-", "+").replaceAll("_", "/")), (c) => c.charCodeAt(0));

export const importKey = (raw) =>
  crypto.subtle.importKey("raw", raw, "AES-GCM", false, ["encrypt", "decrypt"]);

const options = (iv, purpose, device) => ({
  name: "AES-GCM",
  iv,
  additionalData: utf8.encode(`deskdive/1/${purpose}/${device}`),
});

export async function seal(key, purpose, device, value) {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const message = utf8.encode(JSON.stringify(value));
  const sealed = await crypto.subtle.encrypt(options(iv, purpose, device), key, message);
  const all = new Uint8Array(12 + sealed.byteLength);
  all.set(iv);
  all.set(new Uint8Array(sealed), 12);
  return toText(all);
}

export async function open(key, purpose, device, text) {
  const all = toBytes(text);
  const iv = all.subarray(0, 12);
  const message = await crypto.subtle.decrypt(options(iv, purpose, device), key, all.subarray(12));
  return JSON.parse(new TextDecoder().decode(message));
}

/** What the passkey signs: it covers the whole sealed request. */
export async function challenge(nonce, sealed) {
  const inner = await crypto.subtle.digest("SHA-256", toBytes(sealed));
  const all = new Uint8Array(64);
  all.set(toBytes(nonce));
  all.set(new Uint8Array(inner), 32);
  return crypto.subtle.digest("SHA-256", all);
}
