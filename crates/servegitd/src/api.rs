use crate::db::sha256_hex;
use crate::error::{AppError, AppResult};
use crate::service::{AppState, AuthContext, IdempotencyCheck};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{AppendHeaders, IntoResponse, Response},
    routing::{get, patch, post, put},
};
use serde::{Deserialize, Serialize};
use servegit_core::*;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

pub fn router(state: AppState) -> Router {
    Router::new()
        // Principals, SSH keys, Tokens
        .route("/api/v1/principals", post(create_principal))
        .route("/api/v1/principals/me", get(whoami))
        .route("/api/v1/ssh-host-key", get(ssh_host_key))
        .route("/api/v1/principals/{name}/ssh-keys", post(add_ssh_key))
        .route("/api/v1/principals/{name}/ssh-keys/remove", post(remove_ssh_key))
        .route("/api/v1/principals/{name}/tokens", post(create_token))
        .route("/api/v1/principals/{name}/disable", post(disable_principal))
        .route("/api/v1/principals/{name}/enable", post(enable_principal))
        .route("/api/v1/principals/{name}/pause", post(pause_principal))
        .route("/api/v1/principals/{name}/resume", post(resume_principal))
        .route("/api/v1/tokens", get(list_tokens))
        .route("/api/v1/tokens/revoke", post(revoke_token))
        // Repos & Members
        .route("/api/v1/repos", post(create_repo))
        .route("/api/v1/repos/{org}/{repo}", get(get_repo))
        .route("/api/v1/repos/{org}/{repo}/config", patch(update_repo_config))
        .route(
            "/api/v1/repos/{org}/{repo}/members/{principal}",
            put(set_repo_member).delete(remove_repo_member),
        )
        .route("/api/v1/repos/{org}/{repo}/branch-owner", put(set_branch_owner))
        // Pull Requests & Atomic Branch Land
        .route("/api/v1/repos/{org}/{repo}/pulls", post(create_pr).get(list_prs))
        .route(
            "/api/v1/repos/{org}/{repo}/pulls/{number}",
            get(get_pr).patch(update_pr),
        )
        .route(
            "/api/v1/repos/{org}/{repo}/pulls/{number}/approve",
            post(approve_pr),
        )
        .route(
            "/api/v1/repos/{org}/{repo}/pulls/{number}/approvals",
            get(get_pr_approvals),
        )
        .route(
            "/api/v1/repos/{org}/{repo}/pulls/{number}/resolution-diff",
            get(get_pr_resolution_diff),
        )
        .route(
            "/api/v1/repos/{org}/{repo}/pulls/{number}/enqueue",
            post(enqueue_pr),
        )
        .route(
            "/api/v1/repos/{org}/{repo}/pulls/{number}/dequeue",
            post(dequeue_pr),
        )
        .route("/api/v1/repos/{org}/{repo}/pulls/{number}/queue-entry", get(get_queue_entry))
        .route("/api/v1/repos/{org}/{repo}/queue", get(get_queue_status))
        .route("/api/v1/repos/{org}/{repo}/queue/pause", post(pause_queue))
        .route("/api/v1/repos/{org}/{repo}/queue/resume", post(resume_queue))
        .route(
            "/api/v1/repos/{org}/{repo}/flaky-tests",
            post(upsert_flaky_test).get(list_flaky_tests),
        )
        // Issues (Milestone 4)
        .route(
            "/api/v1/repos/{org}/{repo}/issues",
            post(create_issue).get(list_issues),
        )
        .route(
            "/api/v1/repos/{org}/{repo}/issues/{number}",
            get(get_issue).patch(update_issue),
        )
        .route(
            "/api/v1/repos/{org}/{repo}/issues/{number}/claim",
            post(claim_issue),
        )
        .route(
            "/api/v1/repos/{org}/{repo}/issues/{number}/release",
            post(release_issue),
        )
        .route(
            "/api/v1/repos/{org}/{repo}/issues/{number}/comments",
            post(add_issue_comment).get(list_issue_comments),
        )
        .route("/api/v1/repos/{org}/{repo}/status", get(get_repo_status))
        // Trials & Jobs
        .route("/api/v1/repos/{org}/{repo}/trials", post(create_trial))
        .route("/api/v1/repos/{org}/{repo}/jobs", get(list_jobs))
        .route("/api/v1/repos/{org}/{repo}/jobs/{id}", get(get_job))
        .route("/api/v1/repos/{org}/{repo}/jobs/{id}/cancel", post(cancel_job))
        // Worker Protocol
        .route("/api/v1/jobs/claim", post(claim_job))
        .route("/api/v1/jobs/{id}/heartbeat", post(heartbeat_job))
        .route(
            "/api/v1/jobs/{id}/report",
            post(report_job).layer(DefaultBodyLimit::max(MAX_REPORT_BYTES)),
        )
        .route("/api/v1/repos/{org}/{repo}/jobs/{id}/log", get(get_job_log))
        // Events
        .route("/api/v1/events", get(events_handler))
        .layer(middleware::from_fn_with_state(state.clone(), hold_gate))
        // Before the gate, so that a body which does not arrive holds up neither a backup nor the server's end.
        .layer(middleware::from_fn(read_body))
        .layer(middleware::from_fn_with_state(state.clone(), refuse_strangers))
        .route("/healthz", get(healthz).layer(middleware::from_fn_with_state(state.clone(), hold_gate)))
        // Outside of the gate, which it takes for writing itself.
        .route("/api/v1/backup", post(backup))
        .with_state(state)
}

/// A verdict carries the build's output.
const MAX_REPORT_BYTES: usize = 32 * 1024 * 1024;

/// How long a request waits for a snapshot to end before it is refused.
const GATE_WAIT: Duration = Duration::from_secs(10);

/// How long the body of a request may take to arrive.
const BODY_WAIT: Duration = Duration::from_secs(60);

async fn read_body(request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let mut whole = Request::new(body);
    // The largest that any route takes. Each looks at its own limit after this.
    DefaultBodyLimit::max(MAX_REPORT_BYTES).apply(&mut whole);
    match tokio::time::timeout(BODY_WAIT, Bytes::from_request(whole, &())).await {
        Ok(Ok(body)) => next.run(Request::from_parts(parts, Body::from(body))).await,
        Ok(Err(refusal)) => refusal.into_response(),
        Err(_) => AppError::request_timeout("the body of the request did not arrive within 60 seconds").into_response(),
    }
}

/// Refuse new work while the server is stopping or taking a snapshot.
async fn hold_gate(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let Ok(_gate) = tokio::time::timeout(GATE_WAIT, state.gate.read()).await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "the server is stopping or busy, try again\n")
            .into_response();
    };
    next.run(req).await
}

/// The archive as it is written. It breaks off when `tar` fails.
async fn backup(State(state): State<AppState>, headers: HeaderMap) -> AppResult<Response> {
    let auth = extract_auth(&state, &headers)?;
    // For a machine that keeps the archives and may do nothing else here. Only an admin gives such a token.
    if !auth.scopes.contains(&TokenScope::Backup) {
        auth.require_admin()?;
    }
    // `If-None-Match` with the fingerprint of an archive: as long as the tips are those, none is made.
    if let Some(known) = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) {
        let tips = crate::backup::tips_now(&state).await?;
        if known.trim_matches('"') == tips.fingerprint() {
            return Ok((StatusCode::NOT_MODIFIED, of_tips(&tips)).into_response());
        }
    }
    let snapshot = crate::backup::snapshot(&state).await?;
    let told = of_tips(&snapshot.tips);
    let mut tar = snapshot
        .tar()
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let mut archive = tar.stdout.take().expect("piped");
    let mut tar_err = tar.stderr.take().expect("piped");
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = tar_err.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let _snapshot = snapshot;
        loop {
            let mut chunk = Vec::with_capacity(64 * 1024);
            match archive.read_buf(&mut chunk).await {
                Ok(0) => {
                    let stderr = err_task.await.unwrap_or_default();
                    let err = match tar.wait().await {
                        Ok(status) if crate::backup::tar_succeeded(status, &stderr) => return,
                        Ok(status) => std::io::Error::other(format!("tar failed ({status}): {}", stderr.trim())),
                        Err(e) => e,
                    };
                    let _ = tx.send(Err(err)).await;
                    return;
                }
                Ok(_) => {
                    if tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
        }
    });
    Ok((told, Body::from_stream(ReceiverStream { rx })).into_response())
}

fn of_tips(tips: &crate::backup::Tips) -> [(header::HeaderName, String); 2] {
    let etag = format!("\"{}\"", tips.fingerprint());
    [(header::ETAG, etag), (header::HeaderName::from_static("servegit-tips"), tips.text())]
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, Json(serde_json::json!({ "ok": true })))
}

fn extract_raw_token(headers: &HeaderMap) -> AppResult<String> {
    let val = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| AppError::unauthenticated("missing Authorization header"))?;
    let token = val
        .strip_prefix("Bearer ")
        .ok_or_else(|| AppError::unauthenticated("Authorization must use Bearer scheme"))?
        .trim();
    if token.is_empty() {
        return Err(AppError::unauthenticated("empty Bearer token"));
    }
    Ok(token.to_string())
}

fn extract_auth(state: &AppState, headers: &HeaderMap) -> AppResult<AuthContext> {
    let token = extract_raw_token(headers)?;
    state.authenticate_token(&token)
}

/// Before anything of the body is read. What the caller may do, each handler looks at itself.
async fn refuse_strangers(State(state): State<AppState>, request: Request, next: Next) -> Response {
    match extract_auth(&state, request.headers()) {
        Ok(_) => next.run(request).await,
        Err(e) => e.into_response(),
    }
}

fn extract_idem_key(headers: &HeaderMap) -> Option<String> {
    headers
        .get("Idempotency-Key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn json_response(status: StatusCode, body: String) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

struct IdemDropGuard {
    state: AppState,
    principal_id: i64,
    key: Option<String>,
}

impl Drop for IdemDropGuard {
    fn drop(&mut self) {
        if let Some(k) = self.key.take() {
            // Release in_progress reservation if HTTP client disconnected before completion.
            self.state.finish_idempotency(self.principal_id, &k, 500, "");
        }
    }
}

async fn run_idempotent<T, F, Fut>(
    state: &AppState,
    auth: &AuthContext,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    raw_body: &[u8],
    success_status: StatusCode,
    f: F,
) -> Response
where
    T: Serialize,
    F: FnOnce(Option<String>) -> Fut,
    Fut: std::future::Future<Output = AppResult<T>>,
{
    run_idempotent_once(state, auth, headers, method, uri, raw_body, success_status, None, f).await
}

/// With `repeat`, that is kept for a repeated request in place of the answer, which holds a secret.
async fn run_idempotent_once<T, F, Fut>(
    state: &AppState,
    auth: &AuthContext,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    raw_body: &[u8],
    success_status: StatusCode,
    repeat: Option<AppError>,
    f: F,
) -> Response
where
    T: Serialize,
    F: FnOnce(Option<String>) -> Fut,
    Fut: std::future::Future<Output = AppResult<T>>,
{
    let idem_key = extract_idem_key(headers);
    let mut guard = IdemDropGuard {
        state: state.clone(),
        principal_id: auth.principal.id,
        key: None,
    };

    if let Some(ref key) = idem_key {
        let path_q = uri.path_and_query().map(|p| p.as_str()).unwrap_or(uri.path());
        let req_hash = sha256_hex(raw_body);
        match state.begin_idempotency(auth.principal.id, key, method.as_str(), path_q, &req_hash) {
            Ok(IdempotencyCheck::Proceed) => {
                guard.key = Some(key.clone());
            }
            Ok(IdempotencyCheck::Replay {
                status_code,
                response_body,
            }) => {
                let st = StatusCode::from_u16(status_code).unwrap_or(StatusCode::OK);
                return json_response(st, response_body);
            }
            Err(e) => return e.into_response(),
        }
    }

    match f(idem_key.clone()).await {
        Ok(val) => {
            let body = serde_json::to_string(&val).unwrap_or_else(|_| "{}".into());
            if let Some(key) = guard.key.take() {
                let (status, kept) = match &repeat {
                    Some(e) => (e.code.http_status(), serde_json::to_string(&e.envelope()).unwrap_or_else(|_| "{}".into())),
                    None => (success_status.as_u16(), body.clone()),
                };
                state.finish_idempotency(auth.principal.id, &key, status, &kept);
            }
            json_response(success_status, body)
        }
        Err(err) => {
            let status_u16 = err.code.http_status();
            let body = serde_json::to_string(&err.envelope()).unwrap_or_else(|_| "{}".into());
            if let Some(key) = guard.key.take() {
                state.finish_idempotency(auth.principal.id, &key, status_u16, &body);
            }
            err.into_response()
        }
    }
}

fn parse_json<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> AppResult<T> {
    serde_json::from_slice(bytes).map_err(|e| AppError::invalid(format!("invalid JSON body: {e}")))
}

// ---------------------------------------------------------------------------
// Principals, Keys, Tokens
// ---------------------------------------------------------------------------

async fn whoami(State(state): State<AppState>, headers: HeaderMap) -> AppResult<Json<WhoAmI>> {
    let auth = extract_auth(&state, &headers)?;
    Ok(Json(WhoAmI {
        principal: auth.principal,
        scopes: auth.scopes,
    }))
}

async fn ssh_host_key(State(state): State<AppState>, headers: HeaderMap) -> AppResult<Json<SshHostKey>> {
    extract_auth(&state, &headers)?;
    let key = crate::ssh::load_or_create_host_key(&state.config.ssh_host_key_path())?;
    let public_key = key.public_key().to_openssh().map_err(|e| AppError::internal(format!("SSH host key: {e}")))?;
    Ok(Json(SshHostKey { public_key }))
}

async fn create_principal(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let auth = match extract_auth(&state, &headers) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = auth.require_admin() {
        return e.into_response();
    }
    run_idempotent(&state, &auth, &headers, &method, &uri, &body, StatusCode::CREATED, |_| async {
        let req: CreatePrincipalRequest = parse_json(&body)?;
        state.create_principal(Some(auth.principal.id), req)
    })
    .await
}

async fn add_ssh_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let auth = match extract_auth(&state, &headers) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    // Admin scope required for SSH key management (prevents read-only HTTP token -> SSH write escalation).
    if let Err(e) = auth.require_admin() {
        return e.into_response();
    }
    run_idempotent(&state, &auth, &headers, &method, &uri, &body, StatusCode::CREATED, |_| async {
        let req: AddSshKeyRequest = parse_json(&body)?;
        state.add_ssh_key(Some(auth.principal.id), &name, req)
    })
    .await
}

async fn create_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let auth = match extract_auth(&state, &headers) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    // Admin scope required for token minting (prevents expiring-token self-renewal bypass).
    if let Err(e) = auth.require_admin() {
        return e.into_response();
    }
    let repeat = AppError::conflict("this request has made a token already, and a token is shown only once: revoke it and make another one");
    run_idempotent_once(&state, &auth, &headers, &method, &uri, &body, StatusCode::CREATED, Some(repeat), |_| async {
        let req: CreateTokenRequest = parse_json(&body)?;
        state.create_api_token(Some(auth.principal.id), &name, req)
    })
    .await
}

async fn disable_principal(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> AppResult<Json<serde_json::Value>> {
    let auth = extract_auth(&state, &headers)?;
    auth.require_admin()?;
    Ok(Json(state.set_principal_disabled(auth.principal.id, &name, true)?))
}

async fn pause_principal(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> AppResult<Json<serde_json::Value>> {
    let auth = extract_auth(&state, &headers)?;
    auth.require_admin()?;
    Ok(Json(state.set_principal_paused(auth.principal.id, &name, true)?))
}

async fn resume_principal(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> AppResult<Json<serde_json::Value>> {
    let auth = extract_auth(&state, &headers)?;
    auth.require_admin()?;
    Ok(Json(state.set_principal_paused(auth.principal.id, &name, false)?))
}

async fn remove_ssh_key(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(req): Json<RemoveSshKeyRequest>,
) -> AppResult<Json<serde_json::Value>> {
    let auth = extract_auth(&state, &headers)?;
    auth.require_admin()?;
    Ok(Json(state.remove_ssh_key(auth.principal.id, &name, &req.key)?))
}

async fn enable_principal(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> AppResult<Json<serde_json::Value>> {
    let auth = extract_auth(&state, &headers)?;
    auth.require_admin()?;
    Ok(Json(state.set_principal_disabled(auth.principal.id, &name, false)?))
}

async fn list_tokens(State(state): State<AppState>, headers: HeaderMap) -> AppResult<Json<Vec<ApiToken>>> {
    extract_auth(&state, &headers)?.require_admin()?;
    Ok(Json(state.list_api_tokens()?))
}

async fn revoke_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<Json<ApiToken>> {
    let auth = extract_auth(&state, &headers)?;
    auth.require_admin()?;
    Ok(Json(state.revoke_api_token(auth.principal.id, &parse_json(&body)?)?))
}

// ---------------------------------------------------------------------------
// Repos & Members
// ---------------------------------------------------------------------------

async fn create_repo(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let auth = match extract_auth(&state, &headers) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = auth.require_admin() {
        return e.into_response();
    }
    run_idempotent(&state, &auth, &headers, &method, &uri, &body, StatusCode::CREATED, |_| async {
        let req: CreateRepoRequest = parse_json(&body)?;
        state.create_repo(auth.principal.id, req).await
    })
    .await
}

async fn get_repo(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
) -> AppResult<Json<Repo>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    Ok(Json(repo))
}

async fn update_repo_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
    Json(patch): Json<serde_json::Value>,
) -> AppResult<Json<Repo>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::Admin, RepoRole::is_admin)?;
    let updated = state.patch_repo_config(auth.principal.id, &repo, patch)?;
    state.wake_queue();
    Ok(Json(updated))
}

async fn set_repo_member(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, principal)): Path<(String, String, String)>,
    Json(req): Json<SetMemberRequest>,
) -> AppResult<StatusCode> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::Admin, RepoRole::is_admin)?;
    state.set_repo_member(auth.principal.id, &repo, &principal, req.role)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_repo_member(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, principal)): Path<(String, String, String)>,
) -> AppResult<StatusCode> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::Admin, RepoRole::is_admin)?;
    state.remove_repo_member(auth.principal.id, &repo, &principal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_branch_owner(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
    Json(req): Json<SetBranchOwnerRequest>,
) -> AppResult<StatusCode> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::Admin, RepoRole::is_admin)?;
    state.set_branch_owner(auth.principal.id, &repo, &req)?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Pull Requests & Atomic Branch Land
// ---------------------------------------------------------------------------

async fn create_pr(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let auth = match extract_auth(&state, &headers) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let repo = match state.get_repo(&org, &repo_name) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    if let Err(e) =
        state.require_repo_access(&auth, repo.id, TokenScope::RepoWrite, RepoRole::can_write)
    {
        return e.into_response();
    }
    run_idempotent(&state, &auth, &headers, &method, &uri, &body, StatusCode::CREATED, |_| async {
        let req: CreatePullRequest = parse_json(&body)?;
        state.create_pr(&auth.principal, &repo, req).await
    })
    .await
}

#[derive(Deserialize)]
struct ListPrsQuery {
    state: Option<String>,
    head_branch: Option<String>,
    base_branch: Option<String>,
}

async fn list_prs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
    Query(q): Query<ListPrsQuery>,
) -> AppResult<Json<Vec<PullRequest>>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    let st = match q.state.as_deref() {
        Some(s) => Some(
            PrState::parse(s)
                .ok_or_else(|| AppError::invalid(format!("invalid PR state '{s}'")))?,
        ),
        None => None,
    };
    let prs = state.list_prs(
        repo.id,
        st,
        q.head_branch.as_deref(),
        q.base_branch.as_deref(),
    )?;
    Ok(Json(prs))
}

async fn get_pr(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
) -> AppResult<Json<PullRequest>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    let pr = state.get_pr(&repo, number).await?;
    Ok(Json(pr))
}

async fn update_pr(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
    Json(req): Json<UpdatePullRequest>,
) -> AppResult<Json<PullRequest>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    let role =
        state.require_repo_access(&auth, repo.id, TokenScope::RepoWrite, RepoRole::can_write)?;
    let pr = state.update_pr(&auth.principal, role, &repo, number, req).await?;
    Ok(Json(pr))
}

async fn approve_pr(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
    Json(req): Json<ApprovePrRequest>,
) -> AppResult<Json<PrApproval>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoWrite, RepoRole::can_write)?;
    let app = state.approve_pr(&auth.principal, &repo, number, req).await?;
    state.wake_queue();
    Ok(Json(app))
}

async fn get_pr_approvals(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
) -> AppResult<Json<ApprovalStatus>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    let status = state.get_pr_approval_status(&repo, number).await?;
    Ok(Json(status))
}

async fn get_pr_resolution_diff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
) -> AppResult<Json<ResolutionDiffResponse>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    let diff = state.get_pr_resolution_diff(&repo, number)?;
    Ok(Json(diff))
}


// ---------------------------------------------------------------------------
// Trials & Jobs & Worker Protocol
// ---------------------------------------------------------------------------

async fn create_trial(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let auth = match extract_auth(&state, &headers) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let repo = match state.get_repo(&org, &repo_name) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let role = match state.require_repo_access(
        &auth,
        repo.id,
        TokenScope::RepoWrite,
        RepoRole::can_write,
    ) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    run_idempotent(&state, &auth, &headers, &method, &uri, &body, StatusCode::CREATED, |_| async {
        let req: CreateTrialRequest = parse_json(&body)?;
        state.create_trial(&auth.principal, role, &repo, req).await
    })
    .await
}

#[derive(Deserialize)]
struct ListJobsQuery {
    kind: Option<String>,
    state: Option<String>,
    /// The start of the commit that was built, at least 8 characters.
    commit: Option<String>,
    limit: Option<u32>,
}

async fn list_jobs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
    Query(q): Query<ListJobsQuery>,
) -> AppResult<Json<Vec<Job>>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    let kind = match q.kind.as_deref() {
        Some(k) => Some(
            JobKind::parse(k).ok_or_else(|| AppError::invalid(format!("invalid job kind '{k}'")))?,
        ),
        None => None,
    };
    let st = match q.state.as_deref() {
        Some(s) => Some(
            JobState::parse(s)
                .ok_or_else(|| AppError::invalid(format!("invalid job state '{s}'")))?,
        ),
        None => None,
    };
    let commit = q.commit.map(|c| c.to_ascii_lowercase());
    if commit.as_ref().is_some_and(|c| !(8..=64).contains(&c.len()) || !c.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err(AppError::invalid("a commit is named by at least 8 of its characters"));
    }
    let jobs = state.list_jobs(repo.id, kind, st, commit.as_deref(), q.limit.unwrap_or(50))?;
    Ok(Json(jobs))
}

async fn get_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, job_id)): Path<(String, String, i64)>,
) -> AppResult<Json<Job>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    let job = state.get_job(job_id)?;
    if job.repo_id != repo.id {
        return Err(AppError::not_found(format!("job #{job_id} not found")));
    }
    Ok(Json(job))
}

async fn get_job_log(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, job_id)): Path<(String, String, i64)>,
) -> AppResult<String> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    if state.get_job(job_id)?.repo_id != repo.id {
        return Err(AppError::not_found(format!("job #{job_id} not found")));
    }
    std::fs::read_to_string(state.config.job_log_path(job_id))
        .map_err(|_| AppError::not_found(format!("job #{job_id} has no log")))
}

async fn cancel_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, job_id)): Path<(String, String, i64)>,
) -> AppResult<Json<Job>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    let role =
        state.require_repo_access(&auth, repo.id, TokenScope::RepoWrite, RepoRole::can_write)?;
    let job = state.get_job(job_id)?;
    if job.repo_id != repo.id {
        return Err(AppError::not_found(format!("job #{job_id} not found")));
    }
    let updated = state.cancel_job(&auth.principal, role, job_id)?;
    Ok(Json(updated))
}

async fn claim_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ClaimJobRequest>,
) -> AppResult<Response> {
    let auth = extract_auth(&state, &headers)?;
    match state.claim_job(&auth, req)? {
        Some(claimed) => Ok((StatusCode::OK, Json(claimed)).into_response()),
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

async fn heartbeat_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<i64>,
    Json(req): Json<HeartbeatRequest>,
) -> AppResult<Json<HeartbeatResponse>> {
    let auth = extract_auth(&state, &headers)?;
    let resp = state.heartbeat_job(&auth, job_id, req)?;
    Ok(Json(resp))
}

async fn report_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<i64>,
    Json(req): Json<ReportJobRequest>,
) -> AppResult<Json<Job>> {
    let auth = extract_auth(&state, &headers)?;
    let job = state.report_job(&auth, job_id, req).await?;
    if job.kind == JobKind::QueueStage {
        state.wake_queue();
    }
    Ok(Json(job))
}

// ---------------------------------------------------------------------------
// Merge Queue & Flaky Tests (Milestone 3)
// ---------------------------------------------------------------------------

async fn enqueue_pr(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let auth = match extract_auth(&state, &headers) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let repo = match state.get_repo(&org, &repo_name) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let role = match state.require_repo_access(
        &auth,
        repo.id,
        TokenScope::RepoWrite,
        RepoRole::can_write,
    ) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    run_idempotent(&state, &auth, &headers, &method, &uri, &body, StatusCode::CREATED, |_| async {
        let req: EnqueuePrRequest = if body.is_empty() {
            EnqueuePrRequest { priority: 10, despite_claim: false }
        } else {
            parse_json(&body)?
        };
        state.enqueue_pr(&auth.principal, role, &repo, number, req).await
    })
    .await
}

async fn dequeue_pr(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
) -> AppResult<Json<QueueEntry>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    let role =
        state.require_repo_access(&auth, repo.id, TokenScope::RepoWrite, RepoRole::can_write)?;
    let entry = state.dequeue_pr(&auth.principal, role, &repo, number).await?;
    Ok(Json(entry))
}

#[derive(Deserialize)]
struct QueueQuery {
    branch: Option<String>,
}

/// The PR's last entry in the queue, also when it has left it.
async fn get_queue_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
) -> AppResult<Json<QueueEntry>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    Ok(Json(state.get_latest_queue_entry_for_pr(repo.id, number)?))
}

/// For whoever may read the repository; the builders only for an admin, who may see the keys they are known by.
async fn get_repo_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
) -> AppResult<Json<servegit_core::status::RepoStatus>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    Ok(Json(state.repo_status(&repo, auth.require_admin().is_ok()).await?))
}

async fn get_queue_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
    Query(q): Query<QueueQuery>,
) -> AppResult<Json<QueueStatusResponse>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    let branch = q.branch.unwrap_or_else(|| repo.default_branch.clone());
    let status = state.get_queue_status(&repo, &branch)?;
    Ok(Json(status))
}

async fn pause_queue(state: State<AppState>, headers: HeaderMap, path: Path<(String, String)>) -> AppResult<Json<QueueStatusResponse>> {
    set_paused(state, headers, path, true)
}

async fn resume_queue(state: State<AppState>, headers: HeaderMap, path: Path<(String, String)>) -> AppResult<Json<QueueStatusResponse>> {
    set_paused(state, headers, path, false)
}

fn set_paused(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
    paused: bool,
) -> AppResult<Json<QueueStatusResponse>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::Admin, RepoRole::is_admin)?;
    let repo = state.pause_queue(auth.principal.id, &repo, paused)?;
    Ok(Json(state.get_queue_status(&repo, &repo.default_branch)?))
}

async fn upsert_flaky_test(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
    Json(req): Json<CreateFlakyTestRequest>,
) -> AppResult<(StatusCode, Json<FlakyTestEntry>)> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    // Require Land or Admin role so ordinary agents cannot waive flaky tests arbitrarily (H8).
    state.require_repo_access(&auth, repo.id, TokenScope::RepoWrite, RepoRole::can_land)?;
    let entry = state.upsert_flaky_test(&auth.principal, &repo, req)?;
    Ok((StatusCode::CREATED, Json(entry)))
}

async fn list_flaky_tests(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
) -> AppResult<Json<Vec<FlakyTestEntry>>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    let items = state.list_flaky_tests(repo.id)?;
    Ok(Json(items))
}

// ---------------------------------------------------------------------------
// Per-Repo Issues (Milestone 4)
// ---------------------------------------------------------------------------

async fn create_issue(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let auth = match extract_auth(&state, &headers) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let repo = match state.get_repo(&org, &repo_name) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    if let Err(e) =
        state.require_repo_access(&auth, repo.id, TokenScope::RepoWrite, RepoRole::can_write)
    {
        return e.into_response();
    }
    run_idempotent(&state, &auth, &headers, &method, &uri, &body, StatusCode::CREATED, |_| async {
        let req: CreateIssueRequest = parse_json(&body)?;
        state.create_issue(&auth.principal, &repo, req)
    })
    .await
}

#[derive(Deserialize)]
struct ListIssuesQuery {
    state: Option<String>,
    label: Option<String>,
    #[serde(default)]
    unclaimed: bool,
}

async fn list_issues(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name)): Path<(String, String)>,
    Query(q): Query<ListIssuesQuery>,
) -> AppResult<Json<Vec<Issue>>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    let st = match q.state.as_deref() {
        Some(s) => Some(
            IssueState::parse(s)
                .ok_or_else(|| AppError::invalid(format!("invalid issue state '{s}'")))?,
        ),
        None => None,
    };
    let issues = state.list_issues(repo.id, st, q.label.as_deref(), q.unclaimed)?;
    Ok(Json(issues))
}

async fn get_issue(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
) -> AppResult<Json<Issue>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    let issue = state.get_issue(repo.id, number)?;
    Ok(Json(issue))
}

async fn update_issue(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
    Json(req): Json<UpdateIssueRequest>,
) -> AppResult<Json<Issue>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    let role =
        state.require_repo_access(&auth, repo.id, TokenScope::RepoWrite, RepoRole::can_write)?;
    let issue = state.update_issue(&auth.principal, role, &repo, number, req)?;
    Ok(Json(issue))
}

async fn claim_issue(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
    Json(req): Json<ClaimIssueRequest>,
) -> AppResult<Json<Issue>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoWrite, RepoRole::can_write)?;
    let issue = state.claim_issue(&auth.principal, &repo, number, req)?;
    Ok(Json(issue))
}

async fn release_issue(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
) -> AppResult<Json<Issue>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    let role =
        state.require_repo_access(&auth, repo.id, TokenScope::RepoWrite, RepoRole::can_write)?;
    let issue = state.release_issue(&auth.principal, role, &repo, number)?;
    Ok(Json(issue))
}

async fn add_issue_comment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let auth = match extract_auth(&state, &headers) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let repo = match state.get_repo(&org, &repo_name) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    if let Err(e) =
        state.require_repo_access(&auth, repo.id, TokenScope::RepoWrite, RepoRole::can_write)
    {
        return e.into_response();
    }
    run_idempotent(&state, &auth, &headers, &method, &uri, &body, StatusCode::CREATED, |_| async {
        let req: CreateCommentRequest = parse_json(&body)?;
        state.add_issue_comment(&auth.principal, &repo, number, req)
    })
    .await
}

async fn list_issue_comments(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((org, repo_name, number)): Path<(String, String, i64)>,
) -> AppResult<Json<Vec<IssueComment>>> {
    let auth = extract_auth(&state, &headers)?;
    let repo = state.get_repo(&org, &repo_name)?;
    state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
    let comments = state.list_issue_comments(repo.id, number)?;
    Ok(Json(comments))
}

// ---------------------------------------------------------------------------
// Events (pure SQLite tailing + Notify)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct EventsQuery {
    #[serde(default)]
    since: i64,
    repo: Option<String>,
    #[serde(default)]
    follow: bool,
    limit: Option<u32>,
}

struct ReceiverStream {
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
}

impl futures_core::Stream for ReceiverStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// So often an empty line goes over a followed stream on which nothing happens: silence means that it is broken.
const SIGN_OF_LIFE: Duration = Duration::from_secs(20);

async fn events_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> AppResult<Response> {
    let raw_token = extract_raw_token(&headers)?;
    let auth = state.authenticate_token(&raw_token)?;
    auth.require_scope(TokenScope::RepoRead)?;

    let repo_id_filter = if let Some(ref slug) = q.repo {
        let (org, name) = parse_repo_slug(slug).map_err(AppError::invalid)?;
        let repo = state.get_repo(&org, &name)?;
        state.require_repo_access(&auth, repo.id, TokenScope::RepoRead, RepoRole::can_read)?;
        Some(repo.id)
    } else {
        None
    };

    // Looked up before the events are: what comes in between is sent, and has a higher number.
    let newest = state.newest_event()?;
    let time = state.event_time(q.since.min(newest))?.map(|time| (EVENT_TIME, time.to_string()));
    let marks = AppendHeaders([(NEWEST_EVENT, newest.to_string())].into_iter().chain(time));
    if !q.follow {
        let events = state.list_events(&auth, q.since, repo_id_filter, q.limit.unwrap_or(100))?;
        return Ok((marks, Json(events)).into_response());
    }

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    let mut cursor = q.since;
    tokio::spawn(async move {
        // The first one at once: who has connected knows then that nothing on the way holds the stream back.
        let mut life = tokio::time::Instant::now();
        loop {
            // Re-validate token on every wake so revoked/expired tokens stop receiving events.
            let Ok(cur_auth) = state.authenticate_token(&raw_token) else {
                return;
            };
            if cur_auth.require_scope(TokenScope::RepoRead).is_err() {
                return;
            }

            // Pin and enable Notify waiter BEFORE querying SQLite so zero commits are missed.
            let notified = state.events_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let batch = match state.list_events(&cur_auth, cursor, repo_id_filter, 100) {
                Ok(b) => b,
                Err(_) => break,
            };

            if !batch.is_empty() {
                for ev in batch {
                    cursor = ev.seq;
                    let Ok(mut line) = serde_json::to_string(&ev) else {
                        continue;
                    };
                    line.push('\n');
                    if tx.send(Ok(Bytes::from(line))).await.is_err() {
                        return;
                    }
                }
                life = tokio::time::Instant::now() + SIGN_OF_LIFE;
                continue;
            }
            if life <= tokio::time::Instant::now() {
                if tx.send(Ok(Bytes::from_static(b"\n"))).await.is_err() {
                    return;
                }
                life = tokio::time::Instant::now() + SIGN_OF_LIFE;
            }

            tokio::select! {
                _ = notified => {},
                _ = tx.closed() => return,
                _ = tokio::time::sleep_until(life) => {},
            }
        }
    });

    let body = Body::from_stream(ReceiverStream { rx });
    let kind = [(header::CONTENT_TYPE, "application/x-ndjson"), (header::CACHE_CONTROL, "no-cache")];
    Ok((marks, kind, body).into_response())
}
