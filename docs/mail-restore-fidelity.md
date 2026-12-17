# Mail restore fidelity and import engine

Status: decided, December 2026. Tracks issue #10. See also [architecture.md](architecture.md), [security.md](security.md) and [testing.md](testing.md).

## Context

Banksia 1.0 backs up Exchange Online messages as RFC 5322 MIME (`GET /users/{id}/messages/{id}/$value`) and restores them through Graph v1.0 (`POST /users/{id}/mailFolders/{id}/messages` with `Content-Type: text/plain` and Base64 MIME).

That path is reliable on Graph v1.0 and uses narrow permissions (`Mail.Read` / `Mail.ReadWrite`), but it has three fidelity limits in Exchange Online:

1. **Draft appearance (`isDraft = true`).** Exchange sets `MSGFLAG_UNSENT` (`0x00000008`) in `PR_MESSAGE_FLAGS` (`0x0E07`) when a message is created through the standard v1.0 MIME endpoint. Outlook (Classic, New Outlook and OWA) displays restored messages with a `[Draft]` badge and an editable compose surface instead of a delivered email.
2. **Non-MIME Exchange properties.** RFC 5322 MIME does not carry read state (`isRead`), Outlook categories (`categories`), follow-up flags (`flag`), Exchange importance (`importance`), conversation threading (`conversationId`) or MAPI extended properties.
3. **Message size cap.** Single-request MIME create endpoints cap payloads at ~4 MiB after Base64 encoding (~3 MiB raw MIME; enforced as `MAX_MIME_IMPORT`). Larger messages with attachments fail on the MIME path.

## Engines evaluated

Four import paths were evaluated behind Banksia's existing restore interface (`restore plan` → full 64-character SHA-256 hash approval → allowlist and target re-resolution → journaled `restore apply` → immutable audit trail):

1. **`mime_v1` (Graph v1.0 MIME import + metadata PATCH — default).**
   - `POST /v1.0/users/{id}/mailFolders/{fid}/messages` (`text/plain`, Base64 MIME), followed by `PATCH /v1.0/users/{id}/messages/{newId}` to restore `isRead`, `categories`, `flag` and `importance` captured during backup.
2. **JSON create + `PR_MESSAGE_FLAGS` (`0x0E07`) (evaluated and rejected).**
   - In Exchange Online, `PR_MESSAGE_FLAGS` (`Integer 0x0E07`) is **read-only after a message is saved**: a post-create `PATCH` cannot clear `MSGFLAG_UNSENT` on a MIME-imported message. Setting `0x0E07` at creation time requires creating the message from JSON instead of MIME, which strips raw MIME fidelity (headers, S/MIME, inline MIME structure), complicates attachment upload sessions, and still leaves delivery timestamps fragile.
3. **`import_mime_beta` (Graph `/beta` `importMime` + v1.0 metadata PATCH — opt-in).**
   - `POST /beta/users/{id}/mailFolders/{fid}/importMime` (`text/plain`, Base64 MIME), followed by `PATCH /v1.0/users/{id}/messages/{newId}` for `isRead`, `categories`, `flag` and `importance`.
   - Creates the message directly as a non-draft (`isDraft = false`) without routing through transport or Sent Items. Reuses existing format-v1 MIME snapshots without re-backing up.
4. **`mailbox_import_export` (Graph Mailbox Import and Export APIs — Fast Transfer Format).**
   - Backup: `POST /admin/exchange/mailboxes/{mailboxId}/exportItems` (batches of up to 20 item ids returning opaque Exchange Fast Transfer Format / FTF streams).
   - Restore: `POST /admin/exchange/mailboxes/{mailboxId}/createImportSession` returns a pre-authenticated `importUrl` (`outlook.office365.com`, expires at `expirationDateTime`), followed by an anonymous `POST {importUrl}` (no bearer token) with `{"FolderId": ..., "Mode": "create", "Data": "<base64 FTF>"}`.

## Fidelity comparison table

| Property / criterion | `mime_v1` (+ metadata PATCH) | JSON create + `0x0E07` (rejected) | `import_mime_beta` (+ metadata PATCH) | `mailbox_import_export` (FTF) |
| --- | --- | --- | --- | --- |
| **Outlook draft state (`isDraft`)** | **Degraded** — Exchange sets `isDraft = true` (`[Draft]` in Outlook); cannot be cleared via `PATCH` | Non-draft (`0x0E07` at create), but fragile | **Preserved** (`isDraft = false`; appears as delivered mail) | **Full fidelity** (delivered mail stays non-draft; true drafts stay drafts) |
| **Subject, From/To/Cc, `internetMessageId`** | Preserved | Partially preserved (header loss/rewrites) | Preserved | **Full fidelity** |
| **Plain text & HTML bodies** | Preserved (minor line-ending normalisation) | Re-serialised from JSON | Preserved (minor line-ending normalisation) | **Full fidelity** |
| **Inline images & attachments** | Preserved (within size limit) | Requires multi-step `createUploadSession` for >3 MiB; inline CID nuance | Preserved (within size limit) | **Full fidelity** |
| **Maximum message size** | ~3 MiB raw MIME (~4 MiB Base64 request cap) | Up to ~150 MiB via attachment upload sessions | ~3 MiB raw MIME (~4 MiB Base64 request cap) | **Full Exchange mailbox limit** |
| **Read state (`isRead`)** | **Preserved** via v1.0 `PATCH` (since this change) | Preserved | **Preserved** via v1.0 `PATCH` | **Full fidelity** (in FTF stream) |
| **Categories (`categories`)** | **Preserved** via v1.0 `PATCH` | Preserved | **Preserved** via v1.0 `PATCH` | **Full fidelity** (in FTF stream) |
| **Follow-up flag (`flag.flagStatus`)** | **Preserved** via v1.0 `PATCH` | Preserved | **Preserved** via v1.0 `PATCH` | **Full fidelity** (in FTF stream) |
| **Importance (`importance`)** | **Preserved** via v1.0 `PATCH` | Preserved | **Preserved** via v1.0 `PATCH` | **Full fidelity** (in FTF stream) |
| **`receivedDateTime` / `sentDateTime`** | Import time in Exchange (`Date` header kept in MIME) | Can set `0x0E06` at create, fragile | `Date` header preserved; Exchange `receivedDateTime` may reflect import/header rules | **Full fidelity** |
| **`conversationId` / threading** | Regenerated on import | Regenerated | Regenerated on import | **Full fidelity** |
| **MAPI extended properties, S/MIME, IRM / sensitivity labels** | Lost or degraded | Lost | Lost or degraded | **Full fidelity** |
| **Graph API version & stability** | `v1.0` (GA) | `v1.0` (GA, unsupported MAPI hack) | `/beta` (non-GA; subject to change) | `v1.0` and `/beta` (newer Exchange admin API) |
| **Application permissions (restore)** | `Mail.ReadWrite` | `Mail.ReadWrite` | `Mail-Advanced.ReadWrite.All` + `Mail.ReadWrite` (for metadata `PATCH` / folder lookup) | `MailboxItem.ImportExport.All` (+ `Mail.ReadWrite` for folder creation/lookup) |
| **Application permissions (backup)** | `Mail.Read` | `Mail.Read` | `Mail.Read` | `MailboxItem.Export.All` + `Mail.Read` |
| **Exchange RBAC for Applications scoping** | Yes (`Application Mail.Read` / `Mail.ReadWrite`) | Yes | Check tenant support for `Mail-Advanced.ReadWrite` | Yes (`Application MailboxItem.Export` / `MailboxItem.ImportExport`) |
| **Works with existing format-v1 MIME snapshots** | Yes (zero re-backup) | Needs MIME parsing at restore | **Yes (zero re-backup)** | **No** (requires FTF snapshots from `exportItems`) |
| **Offline inspectability & restore-test verification** | Plain MIME inside encrypted blobs; full body/attachment hash verification | Plain MIME | Plain MIME inside encrypted blobs; read-back verifies `isDraft == false` + metadata + body/attachments | Opaque binary FTF in blobs; restore-test verifies read-back via Graph `/messages/{id}` & `/$value` |

## Measurement status and opt-in live fidelity test

Banksia's automated CI suite tests all three supported engines (`mime_v1`, `import_mime_beta`, `mailbox_import_export`) against `banksia-fakegraph`, which models Exchange Online's draft flag on v1.0 MIME import, read-only `isDraft` on `PATCH`, non-draft `/beta/.../importMime`, and anonymous `importUrl` session uploads without bearer token forwarding.

No live Exchange Online tenant run is executed in CI or bundled in this repository. Before switching a customer deployment from `mime_v1` to `import_mime_beta` or `mailbox_import_export`, run the opt-in live fidelity test against a throwaway mailbox:

1. Seed the throwaway source mailbox with representative messages:
   - Unread plain-text message;
   - Read HTML message with `importance = high`, two categories (for example `Finance`, `Urgent`) and a follow-up flag (`flagged`);
   - Message with an inline image and a PDF attachment (< 2 MiB);
   - Message with a 5 MiB attachment (to observe the 3 MiB MIME cap).
2. Back up the throwaway mailbox:
   ```sh
   banksia --config banksia.live.toml backup run --user restore-test@example.onmicrosoft.com --workload mail
   ```
3. Run `banksia restore-test run` first with `restore.mail_engine = "mime_v1"`, then with `restore.mail_engine = "import_mime_beta"` (with `graph.allow_beta_apis = true` and `Mail-Advanced.ReadWrite.All` consented on the throwaway restore-test app).
4. Inspect both `evidence.json` (`checks_passed` includes `non_draft`, `is_read`, `categories`, `flag`, `importance`, `body_sha256`, `attachments_sha256`) and the restored `Banksia Restore/<plan id>` folder in Outlook on the web and New Outlook:
   - Confirm whether `[Draft]` appears;
   - Confirm read/unread badge, categories, red flag, high-importance indicator, received timestamp and attachment preview.

## Recorded decision

### 1. Keep one restore interface and approval model

All mail import engines sit behind the same `restore::mail_engine` interface and the existing restore authorisation controls (`restore.enabled`, `restore.allowed_targets`, full 64-character SHA-256 plan hash approval, snapshot validation, target object-id revalidation, local encrypted journal and immutable audit events). The audit trail records `mail_engine` on `apply_started`. There is **no change** to the approval model.

### 2. Default engine remains `mime_v1` (upgraded with metadata PATCH)

- `restore.mail_engine` defaults to `"mime_v1"`. Existing 1.0 configurations, permissions (`Mail.Read`, `Mail.ReadWrite`) and repositories continue working without change.
- Backup now captures `isRead`, `isDraft`, `importance`, `categories` and `flag.flagStatus` in an optional `MessageMetadata` field inside format-v1 snapshots (backward-compatible with older snapshots that lack it).
- `mime_v1` and `import_mime_beta` immediately `PATCH` those writable Exchange properties onto each newly imported message, closing the categories/flags/read-state gap on GA `v1.0` with no extra permissions.
- The JSON + `PR_MESSAGE_FLAGS` (`0x0E07`) workaround is **rejected** because it sacrifices raw MIME fidelity and relies on undocumented/fragile MAPI creation semantics.

### 3. Policy on Microsoft Graph `/beta` APIs for customers

Microsoft's `/beta` Graph endpoints carry no SLA and may change without notice. Banksia applies four rules:

1. **Never the default.** Unattended production runs use `v1.0` GA endpoints unless an operator opts in explicitly.
2. **Double opt-in enforced by configuration validation.** Selecting a beta engine (`restore.mail_engine = "import_mime_beta"`) is refused at startup and at apply time unless `graph.allow_beta_apis = true` is also set in `banksia.toml`.
3. **When `/beta` is acceptable for customers.** Opting into `import_mime_beta` is acceptable when:
   - Restored messages must appear as non-drafts in Outlook immediately;
   - The customer already has format-v1 MIME snapshots and does not want to re-back up into FTF yet (or messages are under 3 MiB);
   - The operator has verified `import_mime_beta` against a throwaway mailbox in the same tenant using `banksia restore-test run`;
   - The operator accepts that a breaking `/beta` change may require switching `restore.mail_engine` back to `"mime_v1"` (which works immediately against the same snapshots).
4. **Long-term target: GA `mailbox_import_export` (FTF).** For customers requiring full MAPI fidelity (messages > 3 MiB, exact `receivedDateTime`, conversation threading, S/MIME and future calendar/contacts support), the `mailbox_import_export` engine uses the Exchange Mailbox Import and Export APIs (`createImportSession` + anonymous `importUrl`), which Microsoft provides on `v1.0` and scopes via Exchange RBAC for Applications (`Application MailboxItem.Export` and `Application MailboxItem.ImportExport`). FTF restore support is wired behind the `MailRestoreEngine::MailboxImportExport` engine; adding FTF backup export (`exportItems`) is the next incremental follow-up once validated on a live tenant.

### 4. Pre-authenticated `importUrl` security invariant

`createImportSession` returns an `importUrl` on `outlook.office365.com` with an embedded session token. Banksia enforces the same security boundary used for OneDrive download redirects and upload sessions:

- `importUrl` must use HTTPS (except loopback in tests);
- Requests to `importUrl` go through `GraphClient::post_anon_json`, which **never** attaches the Microsoft Graph OAuth bearer token;
- `importUrl` is never logged, written to audit events or persisted to disk;
- Requests use `"Mode": "create"` to preserve Banksia's additive-only restore invariant and are never retried on ambiguous gateway failures.

## Configuration example

```toml
[graph]
# Required only when opting into a Graph /beta engine such as import_mime_beta.
allow_beta_apis = false

[restore]
# "mime_v1" (default, GA v1.0), "import_mime_beta" (requires allow_beta_apis = true),
# or "mailbox_import_export" (requires FTF snapshots and MailboxItem.ImportExport.All).
mail_engine = "mime_v1"
```
