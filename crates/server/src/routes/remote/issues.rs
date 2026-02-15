use api_types::{
    CreateIssueRequest, Issue, ListIssuesResponse, MutationResponse, UpdateIssueRequest,
};
use axum::{
    Router,
    extract::{Json, Path, Query, State},
    response::Json as ResponseJson,
    routing::get,
};
use serde::Deserialize;
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{
    DeploymentImpl,
    error::ApiError,
    routes::tasks::{JudgeTaskRequest, JudgeTaskResponse, call_llm_judge_with_context},
};

#[derive(Debug, Deserialize)]
pub struct ListIssuesQuery {
    pub project_id: Uuid,
}

pub fn router() -> Router<DeploymentImpl> {
    Router::new()
        .route("/issues", get(list_issues).post(create_issue))
        .route(
            "/issues/{issue_id}",
            get(get_issue).patch(update_issue).delete(delete_issue),
        )
        .route(
            "/issues/{issue_id}/llm-judge",
            axum::routing::post(judge_issue_with_llm),
        )
}

async fn list_issues(
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<ListIssuesQuery>,
) -> Result<ResponseJson<ApiResponse<ListIssuesResponse>>, ApiError> {
    let client = deployment.remote_client()?;
    let response = client.list_issues(query.project_id).await?;
    Ok(ResponseJson(ApiResponse::success(response)))
}

async fn get_issue(
    State(deployment): State<DeploymentImpl>,
    Path(issue_id): Path<Uuid>,
) -> Result<ResponseJson<ApiResponse<Issue>>, ApiError> {
    let client = deployment.remote_client()?;
    let response = client.get_issue(issue_id).await?;
    Ok(ResponseJson(ApiResponse::success(response)))
}

async fn create_issue(
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<CreateIssueRequest>,
) -> Result<ResponseJson<ApiResponse<MutationResponse<Issue>>>, ApiError> {
    let client = deployment.remote_client()?;
    let response = client.create_issue(&request).await?;
    Ok(ResponseJson(ApiResponse::success(response)))
}

async fn update_issue(
    State(deployment): State<DeploymentImpl>,
    Path(issue_id): Path<Uuid>,
    Json(request): Json<UpdateIssueRequest>,
) -> Result<ResponseJson<ApiResponse<MutationResponse<Issue>>>, ApiError> {
    let client = deployment.remote_client()?;
    let response = client.update_issue(issue_id, &request).await?;
    Ok(ResponseJson(ApiResponse::success(response)))
}

async fn delete_issue(
    State(deployment): State<DeploymentImpl>,
    Path(issue_id): Path<Uuid>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    let client = deployment.remote_client()?;
    client.delete_issue(issue_id).await?;
    Ok(ResponseJson(ApiResponse::success(())))
}

async fn judge_issue_with_llm(
    State(deployment): State<DeploymentImpl>,
    Path(issue_id): Path<Uuid>,
    Json(payload): Json<JudgeTaskRequest>,
) -> Result<ResponseJson<ApiResponse<JudgeTaskResponse>>, ApiError> {
    let expected_answer = payload.expected_answer.trim().to_string();
    if expected_answer.is_empty() {
        return Err(ApiError::BadRequest(
            "Expected answer is required for LLM judge.".to_string(),
        ));
    }

    let acp_answer = payload
        .acp_answer
        .as_deref()
        .map(str::trim)
        .filter(|answer| !answer.is_empty())
        .ok_or_else(|| {
            ApiError::BadRequest(
                "ACP answer is required for project-board issue judging.".to_string(),
            )
        })?
        .to_string();

    let client = deployment.remote_client()?;
    let issue = client.get_issue(issue_id).await?;

    let response = call_llm_judge_with_context(
        &issue.title,
        issue.description.as_deref(),
        &expected_answer,
        &acp_answer,
    )
    .await?;

    Ok(ResponseJson(ApiResponse::success(response)))
}
