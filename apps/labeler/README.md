# labeler

See DESIGN.md for the moderation queue and interface.

The wisp.place moderation labeler, `moderation.wisp.place`. It signs
[atproto labels](https://atproto.com/specs/label) into an append-only log in the
wisp postgres database (`labeler_labels`) and publishes them:

- `com.atproto.label.subscribeLabels`: the signed label stream, replayable from any sequence number.
- `com.atproto.label.queryLabels`: the newest label per subject and value, negations included.
- `POST /admin/labels` (bearer `LABELER_ADMIN_TOKEN`): emit a label,
  `{ uri, val, neg?, cid?, exp?, note? }`. `note` is the moderator's reason and is stored, never published.

- `POST /admin/holds` (same token): `{ subject, note? }` puts an account DID or a site record on hold,
  `{ subject, release: true }` ends it. `GET /admin/holds` lists the holds in force.

Subjects are account DIDs or site records (`at://<did>/place.wisp.fs/<site>`). The values it may emit are
`LABELER_VALUES`, by default `!takedown`, `!hide`, `phishing`, `malware`, `spam` and `mass-created`. A label is
reversed by emitting the same one with `neg: true`.

Apps learn what the labels mean from the account's `app.bsky.labeler.service` record. It is
`src/service-record.ts`, and `bun scripts/publish-labeler-service.ts` shows what publishing it would change.
With `--publish` and `WISP_MODERATION_PASSWORD` it writes the record.

The hosting service reloads the active `!takedown` labels from the same table every 10 seconds and answers
451 for a taken-down site, or for every site of a taken-down account (`services-rs/hosting-service/src/takedowns.rs`).

The firehose service obeys the same labels: it asks a taken-down owner's PDS for nothing, and with
`WISP_TAKEDOWN_PURGE=on` throws away what is stored (`services-rs/README.md`, "Takedowns").

## Holds

A hold keeps everything we have of an account or a site as it is, for material that has to be preserved. The
subject is taken down and never fetched, and nothing deletes its copies: no purge, no deletion by the owner, no
garbage collection.

Placing one also publishes an ordinary `!takedown`, unless one without an expiry already stands. Both are one
transaction. `purges` in the answer counts purges of the subject before the hold; what those threw away is gone.
While the hold stands, its subject's takedown can neither be negated nor given an expiry. Releasing it leaves the
takedown in place, and the copies are then purged like any other.

Holds are in `moderation_holds` and nowhere else. They must never appear in a label, a label's note, a logged event,
a log line or anything the briefing token can read: a public mark would accuse somebody and warn them. Only a signed-in
moderator sees one, on the report it was placed from.

The interface places one from a report about a child, or when a takedown is given that reason. It cannot release one.

## Configuration

| variable | |
| --- | --- |
| `LABELER_DID` | the labeler account's DID |
| `LABELER_SIGNING_KEY` | hex secp256k1 private key; its `did:key` is the DID document's `#atproto_label` key |
| `LABELER_ADMIN_TOKEN` | bearer token for `POST /admin/labels`, at least 32 characters |
| `DATABASE_URL` | the wisp postgres primary |
| `LABELER_HOST`, `LABELER_PORT` | listen address, default `127.0.0.1:3010` |
| `LABELER_VALUES` | comma-separated label values it may emit |
| `MODERATION_PUBLIC_URL` | https origin of the moderation interface; unset turns the queue and interface off |
| `MODERATOR_DIDS` | comma-separated DIDs allowed to sign in |
| `MODERATION_API_TOKEN` | optional bearer token (≥ 32 characters) that may read the queue and record verdicts, never label |
| `TRIAGE_URL`, `TRIAGE_MODEL` | OpenAI-compatible llama.cpp server for the first pass, and its model (default `bonsai-2-27b`) |
| `REPORT_MAIL_USER`, `REPORT_MAIL_PASSWORD` | SMTP sign-in to mail new reports from reports@wisp.place to contact@wisp.place; without them reports are only in the queue |
| `REPORT_MAIL_HOST`, `REPORT_MAIL_PORT` | SMTP server with TLS from the first byte, default `smtp.purelymail.com:465` |
| `MODERATION_SYNC_INTERVAL_MS` | how often site_cache is read for new sites (default 30000) |

Keep the log: consumers resume from sequence numbers, so it must never be truncated or renumbered.
