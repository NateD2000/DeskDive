import { DurableObject } from "cloudflare:workers";
import { handle } from "./relay.js";

/** One owner, one phone, so one object holds everything. */
export class Relay extends DurableObject {
  fetch(request) {
    return handle(request, this.ctx.storage, this.env);
  }
}

export default {
  fetch(request, env) {
    if (!new URL(request.url).pathname.startsWith("/v1/")) {
      return env.ASSETS.fetch(request);
    }
    return env.RELAY.get(env.RELAY.idFromName("owner")).fetch(request);
  },
};
