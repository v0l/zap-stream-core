# Payment gateway backend

The payment gateway is a hosted collection service (repo `v0l/payment-gateway`). An app asks it to collect money and it says when the money has arrived. zap-stream can use it as a payment backend for top ups instead of running its own Lightning node.

It is not a `LightningNode`. It cannot hand out arbitrary invoices, cancel them on demand or stream settlements, so zap-stream models it as its own backend with its own top up and settlement path.

## What it does and does not do

| Feature | With `payments: gateway` |
| --- | --- |
| Top up through `GET /api/v1/topup` | Yes. Returns the same `pr` bolt11 as before, plus `pay_url` |
| NWC auto top up (low balance) | Yes, it pays the bolt11 the gateway returned |
| Zaps to a streamer (`/api/v1/zap/{pubkey}`) | No. Served by a separate `zaps:` backend (LND or NWC), refused when it is absent. See "Zaps" |
| Withdrawals | No. No working withdrawal route exists, see "Withdrawals" |
| `--reconcile-payments` | Not needed. The poller covers it |
| Sandbox check of description hash support | Recorded at the end of this file after step 4 |

## Config

`payments` still holds exactly one key.

```yaml
payments:
  gateway:
    url: "https://pay.example.com"
    api-key: "pgw_test_..."
    webhook-secret: "..."
    poll-after-secs: 120
```

| Key | Required | Meaning |
| --- | --- | --- |
| `url` | yes | Base URL of the gateway, http or https, no path |
| `api-key` | yes | Project API key with scopes `payments:read` and `payments:write` |
| `webhook-secret` | yes | Signing secret of the webhook endpoint that points at zap-stream |
| `poll-after-secs` | no, default 120 | A pending top up older than this is asked about at the gateway |
| `timeout-secs` | no, default 15 | Timeout of every gateway request |

The project is fixed by the API key and only the lightning method is used, so there are no `project` or `methods` keys.

The gateway sends events to `<public_url>/api/v1/gateway/webhook`. Create a webhook endpoint for the project with that URL in the gateway console (or the `webhook_url` of the tenant) and copy its signing secret into `webhook-secret`.

Start up refuses an empty `url`, `api-key` or `webhook-secret`, a url that is not http or https, and a `poll-after-secs` of 0. The api key and webhook secret are redacted (`***`) in `Debug` output and in every log line. They are never part of an error message.

## Units

The gateway counts BTC payments in msats. zap-stream balances are msats too. A top up of `amount_msats` creates a gateway payment with `currency: "BTC"` and `amount: amount_msats`. There is no conversion and no rate. The lightning method rounds the invoice up to a whole sat, as the gateway documents, so the bolt11 amount can be up to 999 msats more than the requested amount, and the credited amount is the requested one.

## Flow

```
user                 zap-stream                         gateway
 |  GET /topup?amount  |                                   |
 |-------------------->| POST /v1/payments                 |
 |                     |  Idempotency-Key: <uuid>          |
 |                     |  {reference:<uuid>, amount,       |
 |                     |   currency:"BTC",                 |
 |                     |   customer_ref:<pubkey hex>}      |
 |                     |---------------------------------->|
 |                     |<--- {id, pay_url, expires} -------|
 |                     | POST /v1/payments/{id}/attempts   |
 |                     |  {"method":"lightning"}           |
 |                     |---------------------------------->|
 |                     |<--- attempts[0].details.bolt11 ---|
 |                     | insert payment row (pending):     |
 |                     |  payment_hash from the bolt11,    |
 |                     |  external_data = gateway id       |
 |<-- {pr, pay_url} ---|                                   |
 |  pays the bolt11 ---------------------------------------->|
 |                     |<-- POST /api/v1/gateway/webhook --|
 |                     |    payment.paid                   |
 |                     | one transaction:                  |
 |                     |  insert event id, mark row paid,  |
 |                     |  add msats to user balance        |
 |                     |--- 200 -------------------------->|
```

Order matters. The row is stored before the user sees the bolt11, so a payment can never be paid without a row. If the process dies between the gateway calls and the insert, the gateway payment stays unpaid and expires, nobody paid it and nothing is lost.

`pay_url` is added to the `TopupResponse` JSON only when the backend is the gateway. Existing clients ignore the extra field. For every other backend the response is byte for byte what it was.

## Webhook

`POST /api/v1/gateway/webhook`, body `{id, type, created, data:{payment, detail}}`, headers `X-Gateway-Event-Id` and `X-Gateway-Signature: t=<unix>,v1=<hex>` where `v1 = HMAC-SHA256(webhook_secret, "{t}.{raw body}")`.

Checks, in order, and nothing is read from the database or changed before the first two pass:

1. The signature header must parse and `v1` must match, compared in constant time over the raw body bytes. A failure is `401` with an empty body.
2. `t` must be within 300 seconds of now, past or future. Otherwise `401`.
3. The body must be valid json with a payment id, otherwise `400`.
4. The event id is taken from `X-Gateway-Event-Id` and must match the body `id`, otherwise `400`.

Then by type:

| Event | Effect |
| --- | --- |
| `payment.paid` | In one transaction: insert the event id into `gateway_event` (primary key), mark the payment row paid and add its amount to the user balance. A duplicate event id or an already paid row changes nothing and answers `200` |
| `payment.expired`, `payment.cancelled` | Mark the row unpayable (its `expires` is set to now) so pollers stop asking. Never touches the balance |
| `attempt.failed` and all other types | Recorded as seen, no effect, `200` |
| unknown payment id | `200`, logged, no state change (a webhook endpoint can be shared by several apps, a retry would never help) |

A database error answers `500` so the gateway retries. Because the event id insert and the credit are in the same transaction, a crash after receiving the event and before the commit leaves nothing behind and the redelivery credits normally.

The amount credited is the amount stored in our own row when the top up was created, never a number from the webhook body. A paid event whose payment amount differs from our row is logged and still credits our row amount only when the gateway payment is in status `paid`, because the user got exactly what was asked for.

## Poller

A webhook can be lost, for example while zap-stream is down. The gateway retries failed deliveries with exponential backoff: 30 s after the first failure, then 60 s, 120 s and so on up to 6 hours, for 3 days (`backoff_secs` and `WEBHOOK_GIVE_UP_SECS` in the gateway source). The first retry is therefore within 30 seconds, and the 3 day window covers a long outage, but a restart that takes longer than the window, or an endpoint that was never reachable, would lose the money.

Every 30 seconds zap-stream selects gateway rows that are unpaid, not past `expires + 1 day`, and older than `poll-after-secs`, and asks `GET /v1/payments/{id}` for each. A status of `paid` goes through the same transactional credit as the webhook (with a synthetic event id `poll:<gateway id>`, so a webhook and the poller never both credit). `expired` and `cancelled` mark the row like the webhook does. A gateway outage only logs a warning and the next tick tries again. The default of 120 seconds lets the first four webhook retries happen before the poller steps in, so in normal operation the poller finds nothing to do.

## Zaps

NIP-57 requires a zap invoice to commit to the zap request in its description hash, and the gateway cannot set a description hash. An invoice from it is not a valid zap invoice and clients would reject the receipt. So zaps never go through the gateway.

With `payments: gateway`, an optional `zaps:` section takes an LND or NWC backend (same shape as `payments`) and serves the LNURL pay endpoints and zap receipts exactly as before. Without `zaps:`, start up logs a warning naming the missing key, `/.well-known/lnurlp/{name}` answers with an error, and `/api/v1/zap/{pubkey}` answers `zaps are not available on this server`. Zaps are never served as plain invoices. `zaps:` is refused with any other `payments` backend, and refused as `gateway`.

```yaml
payments:
  gateway:
    url: "https://pay.example.com"
    api-key: "pgw_..."
    webhook-secret: "..."
zaps:
  lnd:
    address: "https://localhost:10009"
    cert: "/data/tls.cert"
    macaroon: "/data/admin.macaroon"
```

Description hash support on the sandbox: see the last line of this file.

## Withdrawals

The gateway collects money and has no Lightning node for zap-stream, so it cannot pay a withdrawal. This repository has no working withdrawal route: `Api::withdraw` in `crates/zap-stream/src/api.rs` sits behind the `withdrawal` cargo feature and does not compile (it needs a `voltage_tonic_lnd` dependency and an `lnd` field that no longer exist). A future withdrawal implementation must refuse `payments: gateway` unless it has its own LND or NWC backend.

## Failure cases

| Case | What happens |
| --- | --- |
| Gateway down or 5xx during `topup` | Creating the payment is retried twice on 429, 5xx and timeouts with the same idempotency key (attempt creation is not retried). Then the user gets an error and no payment row exists |
| Gateway times out during `topup` | Requests time out after 15 seconds, same as above. A retry by the user uses a new key, the abandoned gateway payment expires unpaid |
| Attempt creation fails after the payment was created | The user gets an error, no row exists, the gateway payment expires unpaid |
| Bad signature, old timestamp | `401`, no state change |
| Same event delivered twice | Second one is a `200` no op |
| Webhook for an already paid row | `200` no op |
| Paid event, zap-stream crashes before commit | Nothing stored, the gateway redelivers |
| Webhook lost, zap-stream down for hours | Poller credits the row after restart |
| Invoice expires unpaid | `payment.expired` or the poller marks the row, balance untouched |
| Gateway payment amount differs from our row | Row amount is credited, a warning is logged |

## Client

The gateway Rust client crate is not published and the gateway repository has no tags, so a git dependency would pin a bare revision and pull a second reqwest major and TLS stack into the workspace. zap-stream instead has a small typed client over its own reqwest in `crates/zap-stream/src/gateway.rs` with the three calls it needs (create payment, create attempt, get payment) and the webhook verifier.

## Tests

The tests run against an in process fake gateway (axum) that serves the endpoints and can inject a 500, a timeout, a duplicate webhook, a bad signature, an old timestamp and an unknown payment id.

## Sandbox run

Run against the hosted regtest sandbox with a throwaway project, a key with `payments:read` and `payments:write`, a local zap-stream on a throwaway database and a customer regtest node paying the invoices:

| Check | Result |
| --- | --- |
| Top up of 1000 sats | bolt11 and `pay_url` returned, row pending, balance 0 |
| Paid from the regtest customer node | signed `payment.paid` webhook arrived through a tunnel, balance credited once (1000000 msats) |
| Publish after the credit | accepted, stream row created, balance charged per minute |
| Webhook redelivered by the gateway | acknowledged, still one event row, balance unchanged |
| zap-stream killed, invoice paid, webhook endpoint unreachable | after restart the poller credited it once (event id `poll:...`) |
| Payment expired and payment cancelled at the gateway | rows marked `expired` and `cancelled` by the poller, balance unchanged |
| Gateway stopped during a top up | the user gets `gateway returned 503`, no payment row |
| zap-stream restarted with a pending row, then paid | poller credited it once |

A gateway lightning invoice has an empty description hash and `CreateAttempt` accepts only `method`, `option` and `save_method`, so the gateway cannot issue a zap invoice. Revisit if the gateway adds a description hash.
