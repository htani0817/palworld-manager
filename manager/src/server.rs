//! /api/server: Palworld REST API の中継。書き込み系はメンテナンス中に止める。

use axum::extract::State;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::ini::mask_secrets;
use crate::state::App;
use crate::util::{ApiResult, JsonBody};

fn ok() -> Json<Value> {
    Json(json!({ "result": "ok" }))
}

pub async fn info(State(app): State<App>) -> ApiResult {
    app.pal_info().await.map(Json).map_err(|e| e.to_api())
}

pub async fn players(State(app): State<App>) -> ApiResult {
    app.pal_players().await.map(Json).map_err(|e| e.to_api())
}

pub async fn settings(State(app): State<App>) -> ApiResult {
    match app.pal_settings().await.map_err(|e| e.to_api())? {
        Value::Object(m) => Ok(Json(Value::Object(mask_secrets(&m)))),
        other => Ok(Json(other)),
    }
}

pub async fn metrics(State(app): State<App>) -> ApiResult {
    app.pal_metrics().await.map(Json).map_err(|e| e.to_api())
}

#[derive(Deserialize)]
pub struct AnnounceReq {
    message: String,
}

pub async fn announce(State(app): State<App>, JsonBody(req): JsonBody<AnnounceReq>) -> ApiResult {
    let _g = app.ops.exclusive().await?;
    app.pal_announce(&req.message).await.map_err(|e| e.to_api())?;
    Ok(ok())
}

#[derive(Deserialize)]
pub struct UserReq {
    user_id: String,
    #[serde(default)]
    message: Option<String>,
}

pub async fn kick(State(app): State<App>, JsonBody(req): JsonBody<UserReq>) -> ApiResult {
    let _g = app.ops.exclusive().await?;
    app.pal_kick(&req.user_id, req.message.as_deref().unwrap_or("")).await.map_err(|e| e.to_api())?;
    Ok(ok())
}

pub async fn ban(State(app): State<App>, JsonBody(req): JsonBody<UserReq>) -> ApiResult {
    let _g = app.ops.exclusive().await?;
    app.pal_ban(&req.user_id, req.message.as_deref().unwrap_or("")).await.map_err(|e| e.to_api())?;
    Ok(ok())
}

#[derive(Deserialize)]
pub struct UnbanReq {
    user_id: String,
}

pub async fn unban(State(app): State<App>, JsonBody(req): JsonBody<UnbanReq>) -> ApiResult {
    let _g = app.ops.exclusive().await?;
    app.pal_unban(&req.user_id).await.map_err(|e| e.to_api())?;
    Ok(ok())
}

pub async fn save(State(app): State<App>) -> ApiResult {
    let _g = app.ops.exclusive().await?;
    app.pal_save().await.map_err(|e| e.to_api())?;
    Ok(ok())
}

fn default_wait() -> i64 {
    60
}

#[derive(Deserialize)]
pub struct ShutdownReq {
    #[serde(default = "default_wait")]
    wait_time: i64,
    #[serde(default)]
    message: Option<String>,
}

pub async fn shutdown(State(app): State<App>, JsonBody(req): JsonBody<ShutdownReq>) -> ApiResult {
    let _g = app.ops.exclusive().await?;
    app.pal_shutdown(req.wait_time, req.message.as_deref().unwrap_or("")).await.map_err(|e| e.to_api())?;
    Ok(ok())
}

pub async fn stop(State(app): State<App>) -> ApiResult {
    let _g = app.ops.exclusive().await?;
    app.pal_stop().await.map_err(|e| e.to_api())?;
    Ok(ok())
}
