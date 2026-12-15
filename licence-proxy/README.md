# Skink Sync licence proxy

A ~90-line Cloudflare Worker between the desktop app and Creem's licence API. Creem's licence
endpoints require the account's **secret** API key; this Worker keeps that key server-side.

## Set up Creem

1. Create a product **Skink Sync** priced at **$0** (free).
2. In the product's **Delivery** section add **New license key** (set an activation limit if you
   want to cap computers per key, e.g. 3).
3. Copy the product's checkout link — this is the signup page (customers enter name + email and
   receive their key by email and on the confirmation page).
4. Copy the product id (`prod_…`) and an API key from the Creem dashboard (Developers / API keys).
   Use **test mode** keys first.

## Deploy the Worker

```sh
cd licence-proxy
npx wrangler login
# put the product id into wrangler.toml (CREEM_PRODUCT_ID), then:
npx wrangler secret put CREEM_API_KEY     # paste the Creem API key when asked
npx wrangler deploy                        # prints the URL, e.g. https://skink-sync-licence.<you>.workers.dev
```

When going live, set `CREEM_API_BASE = "https://api.creem.io"` in `wrangler.toml`, put the
**live** API key in the secret, and redeploy.

## Point the app at it

Build the app with these environment variables (or edit the defaults at the top of
`src-tauri/src/licence.rs`):

```sh
SKINK_LICENCE_API=https://skink-sync-licence.<you>.workers.dev
SKINK_CHECKOUT_URL=<Creem checkout link>
SKINK_SUPPORT_EMAIL=<support address>
```

For testing, `SKINK_LICENCE_API` can also be set when *running* the app.

## Endpoints

`POST /activate {key, instance_name}`, `POST /validate {key, instance_id}`,
`POST /deactivate {key, instance_id}` → `{status, expires_at, activation, activation_limit, instance}`
or `{message}` with Creem's HTTP status (401 from Creem becomes 502: a configuration problem).
