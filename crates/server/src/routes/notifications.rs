//! HTTP routes for notification device registration and channel testing (#HorsieDev/26).

use crate::error::{ApiResult, ServerError};
use crate::notifications::redact_device_token;
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Path, State};
use std::sync::Arc;
use horsie_api::common::OkResponse;
use horsie_api::notifications::{
    ChannelDeliveryResult, DevicePlatform, NotificationDevice, NotificationDeviceListResponse,
    RegisterDeviceRequest, TestNotificationRequest, TestNotificationResponse,
};
use horsie_extensions::NotificationDeviceRecord;

fn platform_to_str(platform: &DevicePlatform) -> &'static str {
    match platform {
        DevicePlatform::Ios => "ios",
        DevicePlatform::Macos => "macos",
    }
}

fn platform_from_str(s: &str) -> DevicePlatform {
    match s {
        "macos" => DevicePlatform::Macos,
        _ => DevicePlatform::Ios,
    }
}

fn to_api_device(rec: &NotificationDeviceRecord) -> NotificationDevice {
    NotificationDevice::new(
        rec.id.clone(),
        redact_device_token(&rec.token),
        platform_from_str(&rec.platform),
        rec.app_id.clone(),
        rec.label.clone(),
        rec.created_at.to_rfc3339(),
        rec.updated_at.to_rfc3339(),
    )
}

/// `POST /api/v1/notifications/devices` — register or upsert a push device token.
pub async fn register_device(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<RegisterDeviceRequest>,
) -> ApiResult<Json<NotificationDevice>> {
    if req.token.trim().is_empty() {
        return Err(ServerError::bad_request("device token must not be empty"));
    }
    if req.app_id.trim().is_empty() {
        return Err(ServerError::bad_request("app_id must not be empty"));
    }

    let rec = state
        .store
        .upsert_notification_device(
            &req.token,
            platform_to_str(&req.platform),
            &req.app_id,
            req.label.as_deref(),
        )
        .map_err(|e| ServerError::bad_request(e.to_string()))?;

    Ok(Json(to_api_device(&rec)))
}

/// `GET /api/v1/notifications/devices` — list registered devices with redacted tokens.
pub async fn list_devices(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<Json<NotificationDeviceListResponse>> {
    let devices = state
        .store
        .list_notification_devices()
        .map_err(|e| ServerError::internal(format!("failed to list notification devices: {e}")))?
        .iter()
        .map(to_api_device)
        .collect();
    Ok(Json(NotificationDeviceListResponse::new(devices)))
}

/// `DELETE /api/v1/notifications/devices/{token}` — unregister a device token.
pub async fn delete_device(
    State(state): State<Arc<ServerState>>,
    Path(token): Path<String>,
) -> ApiResult<Json<OkResponse>> {
    let deleted = state
        .store
        .delete_notification_device(&token)
        .map_err(|e| ServerError::internal(format!("failed to delete notification device: {e}")))?;
    if !deleted {
        return Err(ServerError::not_found("notification device not found"));
    }
    Ok(Json(OkResponse::new(true)))
}

/// `POST /api/v1/notifications/test` — send a test notification to all enabled channels.
pub async fn send_test_notification(
    State(state): State<Arc<ServerState>>,
    req: Option<Json<TestNotificationRequest>>,
) -> ApiResult<Json<TestNotificationResponse>> {
    let (title, body) = match req {
        Some(Json(r)) => (r.title, r.body),
        None => (None, None),
    };
    let outcomes = state.notifications.send_test(title, body).await;
    let results = outcomes
        .into_iter()
        .map(|o| ChannelDeliveryResult::new(o.channel, o.ok, o.error))
        .collect();
    Ok(Json(TestNotificationResponse::new(results)))
}
