# Entra ID object backup and restore design

Status: design note, December 2026. Tracks issue #9. Review before writing any Entra ID code. See also [architecture.md](architecture.md), [security.md](security.md) and [threat-model.md](threat-model.md).

## Outcome and scope

This design extends Banksia's existing encrypted, write-once repository (format version 1) and plan-approve-apply restore model to Microsoft Entra ID directory objects: users, groups, applications, service principals and Conditional Access policies.

Entra restores carry much higher blast radius than mailbox or OneDrive restores. Mail and OneDrive restores are additive inside one user's data. Entra writes mutate tenant-wide identity, group membership and access policy: a misconfigured Conditional Access policy can lock out every administrator, and a hard-deleted security group cannot be recreated with its original object id. The design therefore treats soft-delete recovery, live-tenant diffing, dependency ordering and stricter approval as first-class requirements.

### Goals

1. Point-in-time backup of Entra ID directory objects, relationships and Conditional Access policies into the existing format-v1 repository, without breaking existing mail or OneDrive backups.
2. Clear classification of every object type and attribute as restorable, partially restorable, or evidence-only.
3. Deterministic restore planning that diffs the snapshot against the live tenant using the read-only backup app, orders dependencies safely and refuses stale plans at apply time.
4. Soft-deleted object recovery (`/directory/deletedItems` and Conditional Access deleted items) preferred over recreation, preserving original object ids wherever Microsoft Graph permits it.
5. Least-privilege read and write app registrations, kept separate from mail and OneDrive credentials, with stricter approval controls for Entra writes.

### Non-goals

- Backing up secrets that Graph never exposes: user passwords and hashes, MFA/FIDO2/Windows Hello registrations, refresh tokens, application client secret values (`passwordCredentials.secretText`) and certificate private keys.
- Restoring on-premises Active Directory-mastered attributes (`onPremisesSyncEnabled = true`). Hybrid objects are restored in on-premises AD and synced forward; Banksia backs them up as evidence and only restores cloud-only attributes and cloud group memberships.
- Automating privileged directory role assignment restores (`RoleManagement.ReadWrite.Directory`). Role assignments are captured as evidence only to avoid creating a privilege-escalation primitive inside the restore app.
- Replacing continuous infrastructure-as-code tools (such as Microsoft365DSC) or backing up Entra sign-in, audit or Intune device logs.

## Repository and snapshot integration

Entra ID fits into repository format version 1 without a format bump:

- **Workload.** `entra` (`Workload::Entra`).
- **Principal tag.** Derived with the existing HMAC-SHA256 identifier key from the tenant's canonical directory GUID (resolved via `GET /organization`, never from a mutable domain name), truncated to 128 bits.
- **Paths.**
  - `principals/<tenant tag>` stores `{ object_id: "<tenant GUID>", upn: "<primary verified domain>" }`.
  - `snapshots/<tenant tag>/entra/<snapshot id>` stores the encrypted `Snapshot` manifest with an optional `entra: Option<EntraSnapshot>` field (`#[serde(default, skip_serializing_if = "Option::is_none")]`), keeping existing v1 mail and drive manifests unchanged.
  - `blobs/<2 hex>/<64 hex>` stores canonicalised JSON documents for each Entra object as normal content-addressed, XChaCha20-Poly1305 encrypted chunks referenced via `ContentRef`.
- **Canonicalisation for deduplication.** Before hashing and storing an object document, Banksia sorts JSON object keys and strips volatile runtime fields (for example `@odata.context`, `signInActivity` if present, transient pagination tokens). Unchanged Entra objects deduplicate across snapshots in the same way unchanged messages and files do.
- **Manifest layout (`EntraSnapshot`).**
  - `tenant_id`: canonical tenant GUID verified on every backup and restore.
  - `delta_links`: map from collection name (`users`, `groups`, `applications`, `service_principals`) to the last `@odata.deltaLink`.
  - `objects`: index of `EntraObjectEntry` records (`id`, `object_type`, `display_name`, `external_key` such as UPN or `appId`, `hybrid_synced: bool`, `restorability`, `content_sha256`, `content: ContentRef`, `relationships: Vec<EntraRelationshipRef>`).
  - `evidence`: summary references to evidence-only collections captured in the same snapshot (directory roles, role assignments, authentication strengths, tenant security policies).

### Incremental backup flow

1. Resolve `GET /organization?$select=id,verifiedDomains` to confirm the tenant GUID.
2. Run Graph delta queries for collections that support them:
   - `/users/delta`
   - `/groups/delta`
   - `/applications/delta`
   - `/servicePrincipals/delta`
   On HTTP 410 or `syncStateNotFound`, fall back to a full collection scan, reusing stored blobs when the canonicalised object hash matches the parent snapshot.
3. For each changed or new object, fetch full restorable attributes and relationship edges (`manager`, `members`, `owners`, `appRoleAssignedTo`, `oauth2PermissionGrants`) that delta responses omit or truncate.
4. Enumerate collections without Graph delta support on each run and compare canonical hashes against the parent snapshot:
   - `/identity/conditionalAccess/policies`
   - `/identity/conditionalAccess/namedLocations`
   - Evidence-only collections (directory roles, role assignments, tenant authorisation and authentication policies).
5. Checkpoint per object in the encrypted local state directory; write the snapshot manifest last so snapshots remain atomic. Any per-object error carries forward the previous version and marks the snapshot `partial = true`.

## Object types, Graph endpoints and restorability

Every Entra object type is explicitly classified as **Restorable**, **Supporting** (restorable as a dependency of another object) or **Evidence-only** (backed up for audit, forensics and manual rebuild, never written by Banksia).

| Object type | Graph read endpoints | Graph restore / write endpoints | Soft-delete recovery (30 days) | Restorability class | Hard-delete & fidelity limits |
| --- | --- | --- | --- | --- | --- |
| **User** (`microsoft.graph.user`) | `GET /users/delta`, `GET /users/{id}`, `/manager`, `/memberOf`, `/assignedLicenses`, `/appRoleAssignments`, `GET /directory/deletedItems/microsoft.graph.user` | `POST /directory/deletedItems/{id}/restore`, `PATCH /users/{id}`, `PUT /users/{id}/manager/$ref` | Yes — preserves `id`, UPN, SID and eligible links | **Restorable** (soft-delete + attribute patch + links) | Passwords, MFA methods, FIDO2 keys and tokens are never backed up. Hard-deleted users cannot be recreated with the original `id` (refused by default). Hybrid (`onPremisesSyncEnabled = true`) AD-mastered fields are evidence-only. |
| **Group — Microsoft 365** (`groupTypes` contains `Unified`) | `GET /groups/delta`, `GET /groups/{id}`, `/members`, `/owners`, `/appRoleAssignments`, `GET /directory/deletedItems/microsoft.graph.group` | `POST /directory/deletedItems/{id}/restore`, `PATCH /groups/{id}`, `POST /groups/{id}/members/$ref`, `POST /groups/{id}/owners/$ref` | Yes — preserves `id` and group links | **Restorable** (soft-delete + attribute patch + membership/owners) | Dynamic membership rules (`membershipRule`, `membershipRuleProcessingState`) are restorable; dynamic members are computed by Entra, not written directly. |
| **Group — Cloud Security** (`securityEnabled = true`, not `Unified`) | Same as above | `PATCH /groups/{id}`, `POST /groups/{id}/members/$ref`, `POST /groups/{id}/owners/$ref`, opt-in `POST /groups` | **No** — Entra permanently deletes security groups immediately (no recycle bin) | **Restorable** (attribute patch + membership/owners; hard-delete recreate opt-in only) | Because security groups skip `/directory/deletedItems`, deletion permanently destroys the `id`. Recreating via `POST /groups` allocates a new `id`; every CA policy, app assignment or SharePoint ACL referencing the old `id` must be updated. Role-assignable groups (`isAssignableToRole = true`) are **evidence-only** for writes. |
| **Application** (`microsoft.graph.application`) | `GET /applications/delta`, `GET /applications/{id}`, `/owners`, `GET /directory/deletedItems/microsoft.graph.application` | `POST /directory/deletedItems/{id}/restore`, `PATCH /applications/{id}`, `POST /applications/{id}/owners/$ref`, opt-in `POST /applications` | Yes — preserves `id` and `appId` | **Restorable** (soft-delete + configuration patch + owners; recreate opt-in) | `passwordCredentials` secrets (`secretText`) and certificate private keys are never returned by Graph and are **evidence-only** (key metadata, expiry dates and public `keyCredentials` are preserved). Restoring an `application` does **not** restore its `servicePrincipal`. |
| **Service Principal** (`microsoft.graph.servicePrincipal`) | `GET /servicePrincipals/delta`, `GET /servicePrincipals/{id}`, `/owners`, `/appRoleAssignedTo`, `/oauth2PermissionGrants`, `GET /directory/deletedItems/microsoft.graph.servicePrincipal` | `POST /directory/deletedItems/{id}/restore`, `PATCH /servicePrincipals/{id}`, `POST /servicePrincipals/{id}/owners/$ref`, `POST /servicePrincipals/{id}/appRoleAssignedTo`, `POST /oauth2PermissionGrants` | Yes — preserves `id`; must be restored separately from its `application` | **Restorable** (soft-delete + patch + assignments/grants) | First-party Microsoft service principals and managed identities are **evidence-only** for lifecycle (only assignments and grants are restorable). SAML token-signing private keys cannot be exported via Graph (certificate metadata only). |
| **Conditional Access policy** (`conditionalAccessPolicy`) | `GET /identity/conditionalAccess/policies`, `GET /identity/conditionalAccess/deletedItems/policies` (beta) | `POST /identity/conditionalAccess/deletedItems/policies/{id}/restore` (beta), `PATCH /identity/conditionalAccess/policies/{id}`, `POST /identity/conditionalAccess/policies` (v1.0 recreate) | Yes — 30-day soft-delete via `/beta/identity/conditionalAccess/deletedItems/policies` (not in `/directory/deletedItems`) | **Restorable** (soft-delete, patch or recreate — Report-Only by default) | Restored or recreated policies default to `enabledForReportingButNotEnforced` unless explicitly overridden and approved. Refused if the policy omits configured break-glass exclusions. |
| **Named Location** (`namedLocation`) | `GET /identity/conditionalAccess/namedLocations` | `PATCH /identity/conditionalAccess/namedLocations/{id}`, `POST /identity/conditionalAccess/namedLocations` | No | **Supporting** (restored before CA policies) | IP ranges and country lists are fully restorable; recreated locations receive a new `id` and require CA reference remapping. |
| **Authentication strengths & contexts** | `GET /identity/conditionalAccess/authenticationStrength/policies`, `/authenticationContextClassReferences` | None | No | **Evidence-only** | Referenced by CA policies. Verified as present during restore planning; not written by Banksia. |
| **Directory roles & role assignments** | `GET /directoryRoles`, `GET /roleManagement/directory/roleAssignments`, `/roleEligibilitySchedules` | None | No | **Evidence-only** | Automatic write access would make the restore app equivalent to Global Administrator. Captured for drift detection, audit and manual recovery. |
| **Tenant security & auth policies** | `GET /policies/authorizationPolicy`, `/policies/authenticationMethodsPolicy`, `/policies/identitySecurityDefaultsEnforcementPolicy`, `/policies/crossTenantAccessPolicy` | None | No | **Evidence-only** | Captured for point-in-time audit, diffing and manual rebuild. Never modified automatically. |

## Recovery modes: soft-delete recovery versus attribute-level restore

When `banksia restore plan --workload entra` evaluates each selected object from a snapshot, it inspects the live tenant (with the read-only backup app) and chooses exactly one recovery path per object:

```
snapshot object selected
  |
  +-- exists in live tenant?
  |     +-- identical restorable attributes & relationships --> NoOp (omitted from actions)
  |     +-- differs from snapshot                           --> Attribute/Relationship Restore
  |                                                             (EntraPatchAttributes + EntraAddRelationship)
  |
  +-- absent from live; exists in deletedItems (or CA deletedItems)?
  |     +--> Soft-Delete Recovery (EntraRestoreDeleted)
  |            preserves original object id, followed by post-restore
  |            attribute & relationship reconciliation if snapshot is newer/different
  |
  +-- absent from both live and deletedItems (hard deleted)
        +-- default (safe)             --> Refuse in plan with HardDeleted diagnostic
        +-- --allow-recreate (opt-in)  --> Recreate (only for cloud security groups,
                                           named locations, CA policies, cloud apps)
                                           + record old_id -> new_id remap in plan & journal
```

### Soft-delete recovery rules

- **Directory objects** (users, M365 groups, applications, service principals): `POST /directory/deletedItems/{id}/restore`.
- **Conditional Access policies**: `POST /beta/identity/conditionalAccess/deletedItems/policies/{id}/restore` (only when `graph.allow_beta_apis = true`; otherwise falls back to v1.0 recreate under `--allow-recreate`, clearly flagged in the plan).
- **Proxy and UPN conflicts**: `autoReconcileProxyConflict` defaults to `false`. If another live object now holds the same UPN or proxy address, recovery fails explicitly rather than silently rewriting identities.
- **Application + Service Principal pairing**: If both an application and its service principal are soft-deleted, the plan emits two distinct `EntraRestoreDeleted` actions in order (`application` before `servicePrincipal`), because restoring one does not restore the other in Entra.

### Attribute-level and relationship restore rules

- **Allowlisted writable attributes only.** Banksia maintains an explicit per-type allowlist of writable properties rather than blindly `PATCH`ing the entire snapshot JSON. Read-only, computed, hybrid-synced (`onPremises*` when `onPremisesSyncEnabled = true`) and secret fields are never sent.
- **Additive by default for relationships.** Group members, group owners, app/service-principal owners, `appRoleAssignedTo` and `oauth2PermissionGrants` are restored additively (missing links are added; current links not present in the snapshot are left untouched). Removing extra links requires passing `--allow-removals` at plan time, which renders every removal explicitly in the plan diff and requires the same signed approval.
- **Partial scalar updates.** Only attributes whose live value differs from the snapshot are included in `EntraPatchAttributes`, keeping the `PATCH` payload minimal and auditable.
- **Hard-delete recreation (`--allow-recreate`).** Never enabled by default and never supported for users (a new user `id` breaks mailbox, OneDrive and third-party SAML/SCIM bindings). Allowed on opt-in for cloud-only security groups, named locations, Conditional Access policies and cloud-only applications. When a plan recreates an object, the executor stores `old_id -> new_id` in the encrypted restore journal and rewrites references in downstream actions within the same plan (for example, pointing a recreated CA policy's `includeGroups` to the recreated security group's new `id`). Any external references outside the plan (SharePoint ACLs, Azure RBAC, third-party SaaS apps) are listed in the plan summary as manual follow-up items.

## Dependency ordering and live-tenant dry-run diffing

### Deterministic dependency tiers

Actions inside an Entra restore plan are sorted into six strict tiers so that every referenced object exists before any relationship or access policy points to it:

```mermaid
flowchart TD
    T0["Tier 0: Pre-flight checks (tenant GUID, break-glass accounts, preconditions)"]
    T1["Tier 1: Named locations"]
    T2["Tier 2: Users, Groups, Applications (soft-delete restore, recreate, scalar PATCH)"]
    T3["Tier 3: Service Principals (soft-delete restore, recreate, scalar PATCH)"]
    T4["Tier 4: Relationships (managers, group owners/members, app owners, role assignments, OAuth2 grants)"]
    T5["Tier 5: Conditional Access policies (Report-Only by default, break-glass verified)"]
    T0 --> T1 --> T2 --> T3 --> T4 --> T5
```

Within each tier:

- **Tier 0 (Pre-flight).** Verify `tenant_id` matches the snapshot's tenant GUID, confirm configured break-glass users and groups exist in the live tenant, and verify every plan precondition.
- **Tier 1 (Named locations).** Restored or created before Conditional Access policies that reference them.
- **Tier 2 (Core principals).** Users, groups and applications are restored from soft-delete (or patched/recreated) without relationship fields (`manager`, `members`, `owners`).
- **Tier 3 (Service principals).** Restored or patched after their backing `application` objects exist.
- **Tier 4 (Relationships).** User `manager` references, group `owners` and `members` (leaf groups before parent groups for nested groups, cycle-checked during planning), application and service-principal `owners`, `appRoleAssignedTo` and `oauth2PermissionGrants`.
- **Tier 5 (Conditional Access policies).** Always last. If any object referenced by a policy (`includeUsers`, `excludeUsers`, `includeGroups`, `excludeGroups`, `includeApplications`, `includeLocations`) failed to restore in Tiers 1–4, the CA policy action is **aborted rather than partially applied**, because a missing exclusion can widen a policy's scope and lock users out.

### Live-tenant dry-run diffing and drift protection

Mail and OneDrive planning only needs the repository plus a target user lookup. Entra planning **must** query the live tenant (with the read-only backup credential) to produce a meaningful, safe plan:

1. **Field-level diff in plan and terminal.** Each `EntraPatchAttributes`, `EntraAddRelationship`, `EntraRemoveRelationship`, `EntraRestoreDeleted` and `EntraRecreate` action records both the live value observed at plan time and the target snapshot value:
   ```text
   patch  group "Finance Approvers" (11111111-...)
     description: "Old" -> "Finance invoice approvers"
     + member: adele@contoso.onmicrosoft.com (00000000-...)
   restore-deleted  user "megan@contoso.onmicrosoft.com" (22222222-...) [soft-deleted 2026-12-10]
   create (report-only)  conditional_access_policy "Require MFA for Admins"
     state: enabled -> enabledForReportingButNotEnforced (default safe mode)
     break-glass exclusions verified: [Emergency-Admins]
   ```
2. **Precondition state hash (TOCTOU guard).** For every live or soft-deleted object in the plan, the planner hashes the observed live state (`precondition_sha256`, or `"absent"` / `"soft_deleted"`). At `restore apply` time, before issuing any write, the executor re-fetches the object and compares its current hash with `precondition_sha256`. If someone modified the object after the plan was approved, `apply` refuses that action (or aborts dependent tiers) rather than silently clobbering concurrent changes.
3. **Dry run (`restore apply --dry-run`).** Runs every approval, signature, expiry, break-glass and precondition check against the live tenant using read-only queries, re-computes the diff, and reports exact `WouldRestore`, `WouldPatch`, `WouldAddLink`, `AlreadyPresent` or `DriftDetected` outcomes with zero writes.
4. **Idempotency.** Rerunning an interrupted plan checks both the local encrypted journal and live tenant state: an object already live with matching attributes reports `AlreadyPresent`; a relationship that already exists (or returns HTTP 400 `added object references already exist`) reports `AlreadyPresent`.

## Least-privilege permissions

Entra backup and restore must **never** reuse the mail/OneDrive restore app (`banksia-restore`). Use separate app registrations with certificate credentials:

| App | Used by | Purpose |
| --- | --- | --- |
| `banksia-entra-backup` (or `banksia-backup` if opted in) | `banksia backup run --workload entra`, `banksia restore plan --workload entra` | Read directory objects, relationships, deleted items and policies. Never writes. |
| `banksia-entra-restore` | `banksia restore apply` (Entra plans only) | Execute approved Entra restores. Keep its certificate offline or behind PAM / just-in-time release. |

### Graph application permissions per object type

Grant only the permissions for the object types configured in `backup.entra.types` / `restore.entra_allowed_types`. Do **not** grant tenant-wide `Directory.ReadWrite.All`.

| Object type / operation | Read permission (application) | Write permission (application) | Notes and narrowing |
| --- | --- | --- | --- |
| Tenant identity & deleted-item inspection | `Organization.Read.All`, `Directory.Read.All` | — | `Directory.Read.All` is required to read `/directory/deletedItems` across types. |
| Users | `User.Read.All` | `User.DeleteRestore.All`, `User.ReadWrite.All` | Protect privileged and break-glass accounts with Entra's built-in privileged-role boundary and **Restricted Management Administrative Units (RMAUs)** so even `User.ReadWrite.All` cannot modify them. |
| Groups & memberships | `Group.Read.All`, `GroupMember.Read.All` | `Group.ReadWrite.All`, `GroupMember.ReadWrite.All` | Entra blocks `Group.ReadWrite.All` from modifying role-assignable groups (`isAssignableToRole = true`); Banksia preserves that boundary. Use RMAUs to shield sensitive security groups. |
| Applications | `Application.Read.All` | `Application.ReadWrite.All` | Needed for `/directory/deletedItems/{id}/restore` on apps and attribute/owner patches. Does not expose secret values. |
| Service principals, app roles & OAuth2 grants | `Application.Read.All`, `DelegatedPermissionGrant.ReadWrite.All` (read via `Directory.Read.All`) | `Application.ReadWrite.All`, `AppRoleAssignment.ReadWrite.All`, `DelegatedPermissionGrant.ReadWrite.All` | Omit `AppRoleAssignment.ReadWrite.All` and `DelegatedPermissionGrant.ReadWrite.All` if you only restore app/SP metadata without consent grants. |
| Conditional Access policies & named locations | `Policy.Read.All` | `Policy.ReadWrite.ConditionalAccess`, `Application.Read.All` | `Application.Read.All` is required by Graph when resolving app IDs in CA policies. |
| Evidence-only roles & tenant policies | `RoleManagement.Read.Directory`, `Policy.Read.All` | **None** | Read-only by design. |

### Permissions Banksia must never request

- `Directory.ReadWrite.All` — overly broad; grants write across unrelated directory schemas.
- `RoleManagement.ReadWrite.Directory` and `PrivilegedAccess.*` — would allow modifying Global Administrator or privileged role assignments.
- `UserAuthenticationMethod.ReadWrite.All` — would allow modifying user MFA methods.
- `Policy.ReadWrite.AuthenticationMethod`, `Policy.ReadWrite.Authorization`, `Policy.ReadWrite.TrustFramework` — tenant-wide security policy writes stay out of scope.

## Stricter approval and security controls

Because Entra writes can alter tenant-wide access control, Banksia adds stricter safeguards on top of the mail/OneDrive restore model (see [security.md](security.md#restore-authorisation)):

1. **Separate kill switch.** `restore.entra_enabled = false` by default, independent of `restore.enabled`. Turning on mail/OneDrive restores never enables Entra writes.
2. **Dedicated restore identity.** `restore.entra_auth` is required for Entra `apply` and never falls back to `restore.auth` or `backup.auth`. Operators can keep the `banksia-entra-restore` private key offline or behind a PAM approval workflow and release it only when applying an approved plan.
3. **Object-type allowlist and protected-id denylist.**
   - `restore.entra_allowed_types` explicitly lists which object types may be written (empty by default).
   - `restore.entra_protected_ids` lists break-glass user ids, emergency-access group ids and critical service principal ids (including Banksia's own app ids). Both `plan` and `apply` refuse any action that modifies a protected id, and refuse any Conditional Access policy restore whose `conditions.users.excludeUsers` / `excludeGroups` does not cover the configured `restore.entra_break_glass_ids`.
4. **Two-person signed approval (default for Entra).**
   - Unlike mail/OneDrive where `--approve <64-hex plan hash>` is sufficient, Entra plans default to requiring a detached Ed25519 signature over the plan's SHA-256 hash produced by a configured approver key (`restore.entra_approver_keys`) distinct from the operator who generated the plan (`--approve <hash> --approval-sig <file>`).
   - Small single-operator tenants can opt out only by setting `restore.entra_require_signed_approval = false` explicitly in `banksia.toml`; even then, the full 64-character plan hash, plan expiry check and precondition drift checks remain mandatory.
5. **Short plan TTL.** Entra plans include `expires` (default 2 hours after creation, maximum 24 hours). `apply` refuses expired plans so an old approved plan cannot be replayed weeks later.
6. **Report-Only default for Conditional Access.** Restored or recreated Conditional Access policies always land in `enabledForReportingButNotEnforced` unless the plan was explicitly built with `--preserve-enforced` (flagged prominently in the plan summary and bound by the plan hash and approver signature).
7. **Full immutable audit trail.** Every Entra `plan_created`, `dry_run`, `apply_started`, per-action outcome (including attribute names changed, without logging secret values) and `apply_finished` event is written append-only to `audit/` in the encrypted repository, alongside Entra's native Directory Audit Logs for the `banksia-entra-restore` service principal.

### Proposed configuration shape (`banksia.toml`)

All new keys are optional so existing 1.0 configurations remain valid:

```toml
[backup.entra]
enabled = false
types = ["user", "group", "application", "service_principal", "conditional_access_policy"]
# Optional dedicated read-only app; falls back to backup.auth if omitted.
# [backup.entra.auth] ...

[restore.entra]
enabled = false
allowed_types = []
protected_ids = [
  "00000000-0000-0000-0000-000000000099", # break-glass exclusion group
]
break_glass_ids = [
  "00000000-0000-0000-0000-000000000099",
]
require_signed_approval = true
approver_public_keys = ["/etc/banksia/entra-approver.pub"]
plan_ttl_minutes = 120

[restore.entra.auth]
client_id = "00000000-0000-0000-0000-000000000003"
certificate_path = "/etc/banksia/entra-restore-cert.pem"
private_key = { file = "/etc/banksia/entra-restore-key.pem" }
```

### Restore tests for Entra

Automated `banksia restore-test run` must never mutate production users, groups or Conditional Access policies. Entra restore testing uses two safe modes:

- **Offline / read-only verification (default).** Decrypt the latest Entra snapshot, verify every blob's AEAD integrity and SHA-256, validate JSON schema and referential integrity across the snapshot, and run a read-only diff against the live tenant (verifying backup freshness and key custody without writing).
- **Canary object test (opt-in, dedicated test scope only).** Against a configured, Banksia-owned canary M365 group or test application in a non-production tenant (or isolated test prefix), verify snapshot -> soft-delete -> `/directory/deletedItems/{id}/restore` -> read-back attribute match, recording the result in the signed evidence pack.

## Threat model delta

Additions to [threat-model.md](threat-model.md) when Entra ID support is implemented:

| Threat | STRIDE | Mitigation |
| --- | --- | --- |
| Restored Conditional Access policy locks out all administrators | Denial of service | Policies restore in Report-Only (`enabledForReportingButNotEnforced`) by default; mandatory break-glass exclusion check; Tier 5 aborts if any excluded group/user failed in earlier tiers. |
| Attacker or rogue operator escalates privileges by modifying a role-assignable group or directory role | Elevation of privilege | `RoleManagement.ReadWrite.Directory` and `Directory.ReadWrite.All` are never requested; role-assignable groups and directory roles are evidence-only; RMAUs shield privileged principals; two-person signed approval. |
| Stale approved plan overwrites legitimate post-incident changes (TOCTOU) | Tampering | Short plan TTL (2h default); per-object `precondition_sha256` checked against live tenant immediately before every write. |
| Stolen `banksia-restore` (mail/drive) credential used to modify Entra | Elevation of privilege | Dedicated `banksia-entra-restore` app registration (`restore.entra.auth`) with no fallback to `restore.auth`; private key kept offline / behind PAM. |
| Hard-deleted security group recreated with new id silently breaks Conditional Access or app ACLs | Tampering / DoS | Hard-deleted objects are refused by default; `--allow-recreate` records `old_id -> new_id` remaps inside the signed plan and explicitly lists out-of-band external references requiring manual update. |
| Compromised backup app reads sensitive directory metadata | Information disclosure | Separate `banksia-entra-backup` app optional; client-side encryption with customer master key; snapshot paths use keyed tenant tags; evidence packs redact display names and UPNs. |

## Implementation phasing

No Entra code is added until this design is reviewed and approved. When ready, implementation splits cleanly into four small, reviewable steps:

1. **Read-only backup.** `Workload::Entra`, `EntraSnapshot` manifest, canonical object blobs, delta + enumeration, evidence-only collections, `banksia-fakegraph` Entra endpoints, `snapshots list/show`.
2. **Planning and live-tenant diff.** `restore plan --workload entra`, object classification (`live` / `soft_deleted` / `hard_deleted`), dependency tiering, human-readable diff, precondition hashes, `--dry-run`.
3. **Soft-delete recovery and additive attribute/relationship restore.** Dedicated `restore.entra.auth`, signed approvals, plan TTL, break-glass guards, journaled execution and audit events.
4. **Opt-in recreation and canary restore test.** `--allow-recreate` with journaled ID remapping, Report-Only Conditional Access recreation, and opt-in canary restore test + evidence pack integration.
