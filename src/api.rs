use crate::{queue, App};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

type Reply = Result<(StatusCode, Json<Value>), Fault>;
pub struct Fault(u16, &'static str);
impl IntoResponse for Fault {
    fn into_response(self) -> Response {
        (
            StatusCode::from_u16(self.0).unwrap(),
            Json(json!({"code":self.1})),
        )
            .into_response()
    }
}
impl From<anyhow::Error> for Fault {
    fn from(_: anyhow::Error) -> Self {
        Self(500, "storage_error")
    }
}
fn ok(value: Value) -> Reply {
    Ok((StatusCode::OK, Json(value)))
}
pub fn router(app: App) -> Router {
    Router::new()
        .route("/v1/status", get(status))
        .route("/v1/resume", post(resume))
        .route("/v1/reviews", post(submit).get(list))
        .route("/v1/reviews/{id}", get(detail))
        .route("/v1/reviews/{id}/result", get(result))
        .route("/v1/reviews/{id}/cancel", post(cancel))
        .layer(DefaultBodyLimit::max(16384))
        .layer(middleware::from_fn_with_state(app.clone(), auth))
        .with_state(app)
}
async fn auth(State(app): State<App>, req: Request<Body>, next: Next) -> Response {
    let token = req
        .headers()
        .get("authorization")
        .and_then(|val| val.to_str().ok())
        .and_then(|val| val.strip_prefix("Bearer "))
        .unwrap_or("");
    if !bool::from(Sha256::digest(token).ct_eq(&app.token_hash)) {
        return Fault(401, "unauthorized").into_response();
    }
    next.run(req).await
}
async fn submit(
    State(app): State<App>,
    body: Result<axum::body::Bytes, axum::extract::rejection::BytesRejection>,
) -> Reply {
    let body = body.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Fault(413, "request_too_large")
        } else {
            Fault(400, "invalid_request")
        }
    })?;
    let req: queue::Request =
        serde_json::from_slice(&body).map_err(|_| Fault(400, "invalid_request"))?;
    if !req.valid(&app.config.repositories) {
        return Err(Fault(400, "invalid_request"));
    }
    let (code, result) = queue::submit(&mut *app.db.lock().await, &req, app.config.queue_limit)?;
    Ok((StatusCode::from_u16(code).unwrap(), Json(result)))
}
async fn detail(State(app): State<App>, Path(id): Path<Uuid>) -> Reply {
    ok(queue::info(&*app.db.lock().await, &id.to_string())?.ok_or(Fault(404, "not_found"))?)
}
async fn result(State(app): State<App>, Path(id): Path<Uuid>) -> Reply {
    let info =
        queue::info(&*app.db.lock().await, &id.to_string())?.ok_or(Fault(404, "not_found"))?;
    if info["state"] != "succeeded" {
        return Err(Fault(409, "not_ready"));
    }
    let path = app.config.state_dir.join(format!("{id}.md"));
    use std::io::Read;
    let mut report = String::new();
    std::fs::File::open(path)
        .and_then(|file| {
            file.take(crate::runner::REPORT_LIMIT as u64 + 1)
                .read_to_string(&mut report)
        })
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound
                && crate::now() - info["updated_at"].as_i64().unwrap_or(0) >= 30 * 86400
            {
                Fault(410, "result_expired")
            } else {
                Fault(500, "result_missing")
            }
        })?;
    if report.len() > crate::runner::REPORT_LIMIT
        || info["result_sha256"] != hex::encode(Sha256::digest(report.as_bytes()))
    {
        return Err(Fault(500, "invalid_report"));
    }
    ok(
        json!({"request_id":id,"head_sha":info["head_sha"],"merge_base_sha":info["merge_base_sha"],"result_markdown":report,"result_sha256":info["result_sha256"]}),
    )
}
#[derive(Deserialize)]
struct Page {
    cursor: Option<i64>,
    limit: Option<i64>,
    state: Option<String>,
}
async fn list(State(app): State<App>, Query(page): Query<Page>) -> Reply {
    let limit = page.limit.unwrap_or(25);
    if !(1..=100).contains(&limit) {
        return Err(Fault(400, "invalid_limit"));
    }
    ok(queue::list(
        &*app.db.lock().await,
        page.cursor.unwrap_or(0),
        limit,
        page.state.as_deref(),
    )?)
}
async fn cancel(State(app): State<App>, Path(id): Path<Uuid>) -> Reply {
    let db = app.db.lock().await;
    db.execute(
        "UPDATE reviews SET cancel=1 WHERE id=? AND state IN ('capturing','queued','running')",
        [id.to_string()],
    )
    .map_err(anyhow::Error::from)?;
    ok(queue::info(&db, &id.to_string())?.ok_or(Fault(404, "not_found"))?)
}
async fn resume(State(app): State<App>) -> Reply {
    app.db
        .lock()
        .await
        .execute("UPDATE settings SET pause=NULL, pause_until=NULL", [])
        .map_err(anyhow::Error::from)?;
    status(State(app)).await
}
async fn status(State(app): State<App>) -> Reply {
    let db = app.db.lock().await;
    let (pause, queued, running): (Option<String>, i64, i64) = db
        .query_row(
            "SELECT pause, (SELECT count(*) FROM reviews WHERE state IN ('capturing','queued')),
         (SELECT count(*) FROM reviews WHERE state='running') FROM settings",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(anyhow::Error::from)?;
    let mut statement = db
        .prepare("SELECT id,state,updated FROM reviews ORDER BY updated DESC,rowid DESC LIMIT 10")
        .map_err(anyhow::Error::from)?;
    let recent = statement
        .query_map([], |row| {
            Ok(json!({
                "request_id":row.get::<_,String>(0)?, "state":row.get::<_,String>(1)?,
                "updated_at":row.get::<_,i64>(2)?
            }))
        })
        .map_err(anyhow::Error::from)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(anyhow::Error::from)?;
    ok(
        json!({"pause_reason":pause,"queued":queued,"running":running,"recent":recent,"job_limit":app.config.job_limit}),
    )
}
