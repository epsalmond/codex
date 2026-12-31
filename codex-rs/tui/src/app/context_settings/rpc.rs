//! Thin app-server v2 RPC helpers for `/context`.
//!
//! Uses `thread/contextSettings/read` and narrow `thread/settings/update`
//! (`contextSettings` only) so root threads and loaded open multi-agent v2
//! sub-agents share one backend source of truth without triggering a model turn
//! or context maintenance.

use crate::app_server_session::is_method_unsupported;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadContextSettingsReadParams;
use codex_app_server_protocol::ThreadContextSettingsReadResponse;
use codex_app_server_protocol::ThreadContextSettingsUpdate;
use codex_app_server_protocol::ThreadSettingsUpdateParams;
use codex_app_server_protocol::ThreadSettingsUpdateResponse;
use codex_protocol::ThreadId;
use uuid::Uuid;

const THREAD_CONTEXT_SETTINGS_READ_METHOD: &str = "thread/contextSettings/read";
const THREAD_SETTINGS_UPDATE_METHOD: &str = "thread/settings/update";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpdateError {
    /// `thread/settings/update` itself failed before committing.
    UpdateFailed(String),
    /// `thread/settings/update` succeeded, but the follow-up readback failed.
    ReadAfterUpdateFailed(String),
}

impl UpdateError {
    pub(crate) fn notice(&self) -> String {
        match self {
            Self::UpdateFailed(error) => format!("Update failed: {error}"),
            Self::ReadAfterUpdateFailed(error) => {
                format!("Update may have applied, but refreshing context settings failed: {error}")
            }
        }
    }
}

pub(crate) async fn read_context_settings(
    handle: &AppServerRequestHandle,
    thread_id: ThreadId,
) -> Result<ThreadContextSettingsReadResponse, String> {
    handle
        .request_typed(ClientRequest::ThreadContextSettingsRead {
            request_id: RequestId::String(Uuid::new_v4().to_string()),
            params: ThreadContextSettingsReadParams {
                thread_id: thread_id.to_string(),
            },
        })
        .await
        .map_err(|err| {
            format_rpc_error(
                "read context settings",
                THREAD_CONTEXT_SETTINGS_READ_METHOD,
                err,
            )
        })
}

pub(crate) async fn update_context_settings(
    handle: &AppServerRequestHandle,
    thread_id: ThreadId,
    update: ThreadContextSettingsUpdate,
) -> Result<(), String> {
    let _: ThreadSettingsUpdateResponse = handle
        .request_typed(ClientRequest::ThreadSettingsUpdate {
            request_id: RequestId::String(Uuid::new_v4().to_string()),
            params: ThreadSettingsUpdateParams {
                thread_id: thread_id.to_string(),
                context_settings: Some(update),
                ..ThreadSettingsUpdateParams::default()
            },
        })
        .await
        .map_err(|err| {
            format_rpc_error(
                "update context settings",
                THREAD_SETTINGS_UPDATE_METHOD,
                err,
            )
        })?;
    Ok(())
}

pub(crate) async fn update_and_read_context_settings(
    handle: &AppServerRequestHandle,
    thread_id: ThreadId,
    update: ThreadContextSettingsUpdate,
) -> Result<ThreadContextSettingsReadResponse, UpdateError> {
    update_context_settings(handle, thread_id, update)
        .await
        .map_err(UpdateError::UpdateFailed)?;
    read_context_settings(handle, thread_id)
        .await
        .map_err(UpdateError::ReadAfterUpdateFailed)
}

fn format_rpc_error(action: &str, method: &str, err: TypedRequestError) -> String {
    match &err {
        TypedRequestError::Server { source, .. } if is_method_unsupported(source, method) => {
            "Update the connected app server to manage thread context settings.".to_string()
        }
        TypedRequestError::Server { source, .. } => source.message.clone(),
        TypedRequestError::Transport { .. } | TypedRequestError::Deserialize { .. } => {
            format!("Could not {action}: {err}")
        }
    }
}
