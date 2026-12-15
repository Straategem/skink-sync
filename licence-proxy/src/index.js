// Skink Sync licence proxy (Cloudflare Worker).
//
// Creem's licence API needs the account's secret API key, which must never ship inside the
// desktop app. The app calls this Worker instead; the Worker adds the key and forwards exactly
// three operations, passing back only the fields the app needs.
//
//   POST /activate    { key, instance_name }
//   POST /validate    { key, instance_id }
//   POST /deactivate  { key, instance_id }
//
// Configuration (see wrangler.toml and README.md):
//   CREEM_API_KEY     secret — `npx wrangler secret put CREEM_API_KEY`
//   CREEM_API_BASE    https://test-api.creem.io (test mode) or https://api.creem.io (live)
//   CREEM_PRODUCT_ID  the Skink Sync product id; keys for any other product are rejected

const ROUTES = {
  "/activate": ["key", "instance_name"],
  "/validate": ["key", "instance_id"],
  "/deactivate": ["key", "instance_id"],
};

const json = (body, status = 200) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", "cache-control": "no-store" },
  });

export default {
  async fetch(request, env) {
    const { pathname } = new URL(request.url);
    const fields = ROUTES[pathname];
    if (request.method === "GET" && pathname === "/") return json({ service: "skink-sync-licence", ok: true });
    if (!fields || request.method !== "POST") return json({ message: "Not found" }, 404);
    if (!env.CREEM_API_KEY) return json({ message: "Licence server is not configured" }, 503);

    let body;
    try {
      body = await request.json();
    } catch {
      return json({ message: "Invalid request" }, 400);
    }
    const payload = {};
    for (const f of fields) {
      const v = body?.[f];
      if (typeof v !== "string" || !v.trim() || v.length > 256) return json({ message: `Missing or invalid ${f}` }, 400);
      payload[f] = v.trim();
    }

    let res, data;
    try {
      res = await fetch(`${env.CREEM_API_BASE || "https://api.creem.io"}/v1/licenses${pathname}`, {
        method: "POST",
        headers: { "x-api-key": env.CREEM_API_KEY, "content-type": "application/json" },
        body: JSON.stringify(payload),
      });
      data = await res.json().catch(() => ({}));
    } catch {
      return json({ message: "Licence service unavailable, please try again later" }, 502);
    }

    // A bad or missing API key is our configuration problem — don't present it as the user's.
    if (res.status === 401) return json({ message: "Licence server configuration error" }, 502);
    if (!res.ok) return json({ message: friendly(res.status, data) }, res.status);

    // Only accept keys for the Skink Sync product.
    if (env.CREEM_PRODUCT_ID && data.product_id && data.product_id !== env.CREEM_PRODUCT_ID) {
      return json({ message: "This licence key is not for Skink Sync" }, 404);
    }

    const instance = (i) => i && { id: i.id, name: i.name, status: i.status };
    return json({
      status: data.status,
      expires_at: data.expires_at ?? null,
      activation: data.activation ?? null,
      activation_limit: data.activation_limit ?? null,
      instance: Array.isArray(data.instance) ? data.instance.map(instance) : instance(data.instance) ?? null,
    });
  },
};

function friendly(status, data) {
  const fromCreem = Array.isArray(data?.message) ? data.message.join("; ") : data?.message;
  switch (status) {
    case 403: return "This licence is already active on the maximum number of computers";
    case 404: return "Licence key not recognised";
    case 409: return "This computer was already deactivated";
    case 410: return "This licence has been revoked or has expired";
    default: return fromCreem || "Licence request failed";
  }
}
