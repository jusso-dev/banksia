//! Pluggable Exchange Online mail import engines behind Banksia's restore
//! interface.
//!
//! Every engine sits behind the same plan, SHA-256 hash approval, allowlist,
//! journal and audit model. See `docs/mail-restore-fidelity.md` for the
//! fidelity matrix, permissions and beta API policy.

use crate::{
    config::MailRestoreEngine,
    snapshot::{MessageFormat, MessageMetadata},
};
use anyhow::{Context, Result, bail};
use banksia_graph::{
    GraphClient,
    types::{MailboxImportSession, Message},
};
use base64::Engine;
use serde_json::{Value, json};

/// Graph limits a single MIME message create / `importMime` request to about
/// 4 MiB after Base64 encoding (~3 MiB raw MIME).
pub const MAX_MIME_IMPORT: u64 = 3 * 1024 * 1024;

pub struct ImportRequest<'a> {
    pub user_id: &'a str,
    pub folder_id: &'a str,
    pub format: MessageFormat,
    pub payload: &'a [u8],
    pub metadata: Option<&'a MessageMetadata>,
}

/// Check engine preconditions (beta opt-in, content format, size limit) before
/// reading repository blobs or making Graph calls.
pub fn preflight(
    engine: MailRestoreEngine,
    allow_beta_apis: bool,
    format: MessageFormat,
    size: u64,
) -> Result<()> {
    if engine.uses_beta() && !allow_beta_apis {
        bail!(
            "mail engine \"{engine}\" uses Microsoft Graph beta APIs; set graph.allow_beta_apis = true to opt in"
        );
    }
    match engine {
        MailRestoreEngine::MimeV1 | MailRestoreEngine::ImportMimeBeta => {
            if format != MessageFormat::Mime {
                bail!(
                    "mail engine \"{engine}\" requires MIME snapshots, but this message is stored as {format:?}"
                );
            }
            if size > MAX_MIME_IMPORT {
                bail!(
                    "message is {size} bytes; MIME import ({engine}) is limited to about {MAX_MIME_IMPORT} bytes (see docs/mail-restore-fidelity.md)"
                );
            }
        }
        MailRestoreEngine::MailboxImportExport => {
            if format != MessageFormat::Ftf {
                bail!(
                    "mail engine \"{engine}\" requires Fast Transfer Format (FTF) snapshots; this message is stored as MIME (use mime_v1 or import_mime_beta; see docs/mail-restore-fidelity.md)"
                );
            }
        }
    }
    Ok(())
}

/// Import one message into `folder_id` using the configured engine and return
/// the new tenant message id.
pub async fn import_message(
    graph: &GraphClient,
    engine: MailRestoreEngine,
    allow_beta_apis: bool,
    req: ImportRequest<'_>,
) -> Result<String> {
    preflight(
        engine,
        allow_beta_apis,
        req.format,
        req.payload.len() as u64,
    )?;
    match engine {
        MailRestoreEngine::MimeV1 => {
            let body = base64::engine::general_purpose::STANDARD.encode(req.payload);
            let m: Message = graph
                .post_bytes(
                    &format!(
                        "/users/{}/mailFolders/{}/messages",
                        req.user_id, req.folder_id
                    ),
                    body.into_bytes().into(),
                    "text/plain",
                )
                .await?;
            patch_metadata(graph, req.user_id, &m.id, req.metadata).await?;
            Ok(m.id)
        }
        MailRestoreEngine::ImportMimeBeta => {
            let body = base64::engine::general_purpose::STANDARD.encode(req.payload);
            let m: Message = graph
                .post_beta_bytes(
                    &format!(
                        "/users/{}/mailFolders/{}/importMime",
                        req.user_id, req.folder_id
                    ),
                    body.into_bytes().into(),
                    "text/plain",
                )
                .await?;
            patch_metadata(graph, req.user_id, &m.id, req.metadata).await?;
            Ok(m.id)
        }
        MailRestoreEngine::MailboxImportExport => {
            let sess: MailboxImportSession = graph
                .post_json(
                    &format!(
                        "/admin/exchange/mailboxes/{}/createImportSession",
                        req.user_id
                    ),
                    &json!({}),
                )
                .await?;
            let data = base64::engine::general_purpose::STANDARD.encode(req.payload);
            let imported: Value = graph
                .post_anon_json(
                    &sess.import_url,
                    &json!({
                        "FolderId": req.folder_id,
                        "Mode": "create",
                        "Data": data,
                    }),
                )
                .await?;
            let id = imported
                .get("id")
                .or_else(|| imported.get("itemId"))
                .or_else(|| imported.get("Id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .context("mailbox import session response did not include an item id")?;
            Ok(id.to_string())
        }
    }
}

async fn patch_metadata(
    graph: &GraphClient,
    user_id: &str,
    message_id: &str,
    metadata: Option<&MessageMetadata>,
) -> Result<()> {
    let Some(body) = metadata.and_then(MessageMetadata::patch_body) else {
        return Ok(());
    };
    let _: Message = graph
        .patch_json(&format!("/users/{user_id}/messages/{message_id}"), &body)
        .await?;
    Ok(())
}
