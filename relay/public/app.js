import { challenge, importKey, open, seal, toBytes, toText } from "./seal.js";

const $ = (id) => document.getElementById(id);
let phone; // { device, token, key, credential }
let shown; // the id of the request on screen
let expires = 0;
let busy = false;

/** The sealing key is kept so that page code can use it but never read it out. */
function store(mode, action) {
  return new Promise((resolve, reject) => {
    const opening = indexedDB.open("deskdive", 1);
    opening.onupgradeneeded = () => opening.result.createObjectStore("phone");
    opening.onerror = () => reject(opening.error);
    opening.onsuccess = () => {
      const work = opening.result.transaction("phone", mode);
      const request = action(work.objectStore("phone"));
      work.oncomplete = () => resolve(request.result);
      work.onerror = () => reject(work.error);
    };
  });
}
const load = () => store("readonly", (s) => s.get("phone"));
const save = (value) => store("readwrite", (s) => s.put(value, "phone"));

async function call(method, path, data) {
  const response = await fetch(path, {
    method,
    headers: { Authorization: `Bearer ${phone.token}` },
    body: data && JSON.stringify(data),
  });
  return { status: response.status, data: await response.json().catch(() => ({})) };
}

function show(title, note = "", yes = null) {
  $("title").textContent = title;
  $("note").textContent = note;
  $("facts").hidden = $("picture").hidden = $("no").hidden = true;
  $("yes").hidden = !yes;
  $("yes").textContent = yes ?? "";
}

const idle = (note = "I'll notify you when Deskdive needs a yes.") => {
  shown = null;
  show("Nothing to approve", note);
};

async function pushOn() {
  if ((await Notification.requestPermission()) !== "granted") return false;
  const worker = await navigator.serviceWorker.ready;
  const { key } = (await call("GET", "/v1/push")).data;
  const subscription = await worker.pushManager.subscribe({
    userVisibleOnly: true,
    applicationServerKey: toBytes(key),
  });
  const { status } = await call("POST", "/v1/push", { endpoint: subscription.endpoint });
  return status === 200;
}

async function enroll(sealed, id) {
  // Asked first, while the tap still counts as one.
  const notify = await pushOn().catch(() => false);
  const created = await navigator.credentials.create({
    publicKey: {
      rp: { id: location.hostname, name: "Deskdive" },
      user: { id: crypto.getRandomValues(new Uint8Array(16)), name: "Deskdive", displayName: "Deskdive" },
      challenge: crypto.getRandomValues(new Uint8Array(32)),
      pubKeyCredParams: [{ type: "public-key", alg: -7 }],
      authenticatorSelection: { userVerification: "required", residentKey: "required" },
      attestation: "none",
    },
  });
  const model = await navigator.userAgentData?.getHighEntropyValues?.(["model"]);
  const answer = {
    kind: "enrolled",
    passkey: {
      credential_id: toText(created.rawId),
      public_key: toText(created.response.getPublicKey()),
    },
    phone: model?.model || navigator.userAgentData?.platform || "Unknown phone",
  };
  await save({ ...phone, credential: answer.passkey.credential_id });
  phone.credential = answer.passkey.credential_id;
  await send(id, answer);
  idle(
    notify
      ? "Now click Confirm on your computer. You can add this page to your home screen."
      : "Now click Confirm on your computer. Notifications are off, so open this page to approve.",
  );
}

async function send(id, answer) {
  const sealed = await seal(phone.key, "answer", phone.device, answer);
  const { status } = await call("POST", "/v1/answer", { id, sealed });
  if (status !== 200) throw new Error("It was already handled at the desk, or it ran out.");
}

async function approve(request, sealed, id) {
  const got = await navigator.credentials.get({
    publicKey: {
      rpId: location.hostname,
      challenge: await challenge(request.nonce, sealed),
      allowCredentials: [{ type: "public-key", id: toBytes(phone.credential) }],
      userVerification: "required",
    },
  });
  await send(id, {
    kind: "approve",
    assertion: {
      credential_id: toText(got.rawId),
      authenticator_data: toText(got.response.authenticatorData),
      client_data: toText(got.response.clientDataJSON),
      signature: toText(got.response.signature),
    },
  });
  idle("Approved. Deskdive checks the screen once more before it acts.");
}

/** One tap at a time, and what went wrong stays on screen. */
const tap = (action) => async () => {
  if (busy) return;
  busy = $("yes").disabled = $("no").disabled = true;
  try {
    await action();
  } catch (error) {
    $("note").textContent =
      error.name === "NotAllowedError" ? "That was cancelled. Try again." : error.message;
  } finally {
    busy = $("yes").disabled = $("no").disabled = false;
  }
};

function present(request, sealed, id) {
  if (request.kind === "enroll") {
    show("Use this phone to approve", "You'll make a passkey with your face, finger or PIN.", "Set up");
    $("yes").onclick = tap(() => enroll(sealed, id));
    return;
  }
  show(request.action, request.note ?? "", "Approve");
  $("app").textContent = request.app;
  $("facts").hidden = $("no").hidden = false;
  if (request.image) {
    URL.revokeObjectURL($("picture").src);
    $("picture").src = URL.createObjectURL(new Blob([toBytes(request.image)], { type: "image/jpeg" }));
    $("picture").hidden = false;
  }
  $("yes").onclick = tap(() => approve(request, sealed, id));
  $("no").onclick = tap(async () => {
    await send(id, { kind: "deny" });
    idle("Denied. Deskdive won't do it.");
  });
}

async function refresh() {
  if (busy || document.hidden) return;
  const { status, data } = await call("GET", "/v1/request");
  if (busy) return;
  if (status === 401) {
    shown = null;
    show("This phone is no longer set up", "Run deskdive remote enroll on your computer.");
  } else if (status === 404) {
    if (shown) idle("That one was handled at the desk, or it ran out.");
    else if (shown === undefined) idle();
  } else if (status === 200 && data.id !== shown) {
    const request = await open(phone.key, "request", phone.device, data.sealed);
    shown = data.id;
    expires = data.expires;
    present(request, data.sealed, data.id);
    tick();
  }
}

function tick() {
  const left = Math.max(0, Math.round((expires - Date.now()) / 1000));
  $("left").textContent = `${Math.floor(left / 60)}:${String(left % 60).padStart(2, "0")}`;
}

async function start() {
  await navigator.serviceWorker.register("/sw.js");
  // #enroll.<device>.<token>.<key>: this part never reaches the server.
  const [word, device, token, key] = location.hash.slice(1).split(".");
  if (word === "enroll" && device && token && key) {
    history.replaceState(null, "", "/");
    phone = { device, token, key: await importKey(toBytes(key)) };
  } else {
    phone = await load();
  }
  if (!phone) {
    show("This phone is not set up", "Run deskdive remote enroll on your computer and scan the code.");
    return;
  }
  const poll = () => refresh().catch(() => ($("note").textContent = "Can't reach Deskdive right now."));
  await poll();
  setInterval(poll, 3000);
  setInterval(tick, 500);
  document.addEventListener("visibilitychange", poll);
}

start().catch((error) => show("Something went wrong", error.message));
