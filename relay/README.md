# Phone approval relay

A Cloudflare Worker that passes sealed messages between DeskDive and your
phone, and serves the phone page. It cannot read the messages, and DeskDive
checks every answer itself, so the worst it can do is lose or delay one.

## Put it online

Needs a Cloudflare account and a domain on it. Use 2FA on that account: whoever
controls this Worker controls the page you approve on.

1. `npx wrangler login`
2. Make the push key: `node e2e/vapid.mjs | npx wrangler secret put VAPID_PRIVATE_JWK`
3. Give the relay this computer's token without showing it:
   `deskdive remote token | npx wrangler secret put DEVICE_TOKEN`
4. `npx wrangler deploy --domain approve.example.com`
5. Set `relay_url` under `[remote_approval]`, then `deskdive remote enroll`.

## Test

- `npm test`: the relay's rules.
- `node e2e/page.mjs <path to msedge.exe or chrome> <empty folder>`: the phone
  page in a hidden browser with a virtual passkey: pair, approve, deny, cancel.