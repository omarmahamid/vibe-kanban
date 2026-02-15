use std::{path::PathBuf, time::Duration};

use anyhow;
use axum::{
    Extension, Json, Router,
    extract::{
        Query, State,
        ws::{WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    middleware::from_fn_with_state,
    response::{IntoResponse, Json as ResponseJson},
    routing::{delete, get, post, put},
};
use db::models::{
    image::TaskImage,
    repo::{Repo, RepoError},
    task::{CreateTask, Task, TaskStatus, TaskWithAttemptStatus, UpdateTask},
    workspace::{CreateWorkspace, Workspace},
    workspace_repo::{CreateWorkspaceRepo, WorkspaceRepo},
};
use deployment::Deployment;
use executors::profile::ExecutorProfileId;
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use services::services::{
    container::ContainerService, image::ImageService, remote_client::RemoteClient,
    workspace_manager::WorkspaceManager,
};
use sqlx::Error as SqlxError;
use ts_rs::TS;
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{
    DeploymentImpl, error::ApiError, middleware::load_task_middleware,
    routes::task_attempts::WorkspaceRepoInput,
};

#[derive(Debug, Serialize, Deserialize)]
pub struct TaskQuery {
    pub project_id: Uuid,
}

const DEFAULT_AZURE_OPENAI_API_4_VERSION: &str = "2024-12-01-preview";

#[derive(Debug, Deserialize)]
pub struct JudgeTaskRequest {
    pub expected_answer: String,
    #[serde(default)]
    pub acp_answer: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgeVerdict {
    Pass,
    Fail,
    NeedsReview,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JudgeTaskResponse {
    pub verdict: JudgeVerdict,
    pub score: u8,
    pub summary: String,
    pub matched_points: Vec<String>,
    pub missing_points: Vec<String>,
    pub incorrect_points: Vec<String>,
    pub expected_answer: String,
    pub acp_answer: String,
    pub model: String,
}

#[derive(Debug)]
struct AzureOpenAiJudgeConfig {
    api_key: String,
    endpoint: String,
    api_version: String,
    deployment_name: String,
}

impl AzureOpenAiJudgeConfig {
    fn from_env() -> Result<Self, ApiError> {
        let api_key = required_env("AZURE_OPENAI_API_4_KEY")?;
        let endpoint = required_env("AZURE_OPENAI_4_ENDPOINT")?;
        let deployment_name = required_env("AZURE_OPENAI_DEPLOYMENT_4_NAME")?;
        let api_version = std::env::var("AZURE_OPENAI_API_4_VERSION")
            .ok()
            .and_then(|value| {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            })
            .unwrap_or_else(|| DEFAULT_AZURE_OPENAI_API_4_VERSION.to_string());

        Ok(Self {
            api_key,
            endpoint,
            api_version,
            deployment_name,
        })
    }

    fn request_url(&self) -> String {
        format!(
            "{}/openai/deployments/{}/chat/completions?api-version={}",
            self.endpoint.trim_end_matches('/'),
            self.deployment_name,
            self.api_version
        )
    }
}

#[derive(Debug, Serialize)]
struct AzureChatCompletionsRequest<'a> {
    messages: Vec<AzureChatMessage<'a>>,
    temperature: f32,
    max_tokens: u16,
    response_format: AzureResponseFormat<'a>,
}

#[derive(Debug, Serialize)]
struct AzureChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Debug, Serialize)]
struct AzureResponseFormat<'a> {
    #[serde(rename = "type")]
    format_type: &'a str,
}

#[derive(Debug, Deserialize)]
struct AzureChatCompletionsResponse {
    choices: Vec<AzureChatChoice>,
}

#[derive(Debug, Deserialize)]
struct AzureChatChoice {
    message: AzureChatResponseMessage,
}

#[derive(Debug, Deserialize)]
struct AzureChatResponseMessage {
    content: Value,
}

pub async fn get_tasks(
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<TaskQuery>,
) -> Result<ResponseJson<ApiResponse<Vec<TaskWithAttemptStatus>>>, ApiError> {
    let tasks =
        Task::find_by_project_id_with_attempt_status(&deployment.db().pool, query.project_id)
            .await?;

    Ok(ResponseJson(ApiResponse::success(tasks)))
}

pub async fn stream_tasks_ws(
    ws: WebSocketUpgrade,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<TaskQuery>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| async move {
        if let Err(e) = handle_tasks_ws(socket, deployment, query.project_id).await {
            tracing::warn!("tasks WS closed: {}", e);
        }
    })
}

async fn handle_tasks_ws(
    socket: WebSocket,
    deployment: DeploymentImpl,
    project_id: Uuid,
) -> anyhow::Result<()> {
    // Get the raw stream and convert LogMsg to WebSocket messages
    let mut stream = deployment
        .events()
        .stream_tasks_raw(project_id)
        .await?
        .map_ok(|msg| msg.to_ws_message_unchecked());

    // Split socket into sender and receiver
    let (mut sender, mut receiver) = socket.split();

    // Drain (and ignore) any client->server messages so pings/pongs work
    tokio::spawn(async move { while let Some(Ok(_)) = receiver.next().await {} });

    // Forward server messages
    while let Some(item) = stream.next().await {
        match item {
            Ok(msg) => {
                if sender.send(msg).await.is_err() {
                    break; // client disconnected
                }
            }
            Err(e) => {
                tracing::error!("stream error: {}", e);
                break;
            }
        }
    }
    Ok(())
}

pub async fn get_task(
    Extension(task): Extension<Task>,
    State(_deployment): State<DeploymentImpl>,
) -> Result<ResponseJson<ApiResponse<Task>>, ApiError> {
    Ok(ResponseJson(ApiResponse::success(task)))
}

fn required_env(name: &str) -> Result<String, ApiError> {
    match std::env::var(name) {
        Ok(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(ApiError::BadRequest(format!(
                    "LLM judge is not configured. Environment variable '{}' is empty.",
                    name
                )))
            } else {
                Ok(trimmed.to_string())
            }
        }
        Err(_) => Err(ApiError::BadRequest(format!(
            "LLM judge is not configured. Missing environment variable '{}'.",
            name
        ))),
    }
}

fn parse_judge_verdict(value: Option<&str>) -> JudgeVerdict {
    let normalized = value.unwrap_or_default().trim().to_lowercase();
    match normalized.as_str() {
        "pass" | "passed" => JudgeVerdict::Pass,
        "fail" | "failed" => JudgeVerdict::Fail,
        _ => JudgeVerdict::NeedsReview,
    }
}

fn parse_judge_score(value: Option<&Value>, fallback: &JudgeVerdict) -> u8 {
    let fallback_score = match fallback {
        JudgeVerdict::Pass => 100,
        JudgeVerdict::Fail => 0,
        JudgeVerdict::NeedsReview => 50,
    };

    let score = match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    };

    score
        .map(|s| s.clamp(0.0, 100.0).round() as u8)
        .unwrap_or(fallback_score)
}

fn parse_string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn extract_json_object(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with("```") {
        let mut lines = trimmed.lines();
        let _ = lines.next();
        let fenced_payload = lines
            .take_while(|line| !line.trim_start().starts_with("```"))
            .collect::<Vec<_>>()
            .join("\n");

        let fenced_payload = fenced_payload.trim();
        if !fenced_payload.is_empty() {
            return Some(fenced_payload.to_string());
        }
    }

    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end < start {
        return None;
    }

    Some(trimmed[start..=end].to_string())
}

fn extract_content_from_message(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Array(parts) => {
            let text_parts = parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| part.get("content").and_then(Value::as_str))
                })
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>();

            if text_parts.is_empty() {
                None
            } else {
                Some(text_parts.join("\n"))
            }
        }
        _ => None,
    }
}

async fn latest_acp_summary_for_task(
    deployment: &DeploymentImpl,
    task_id: Uuid,
) -> Result<Option<String>, ApiError> {
    let query = r#"
        SELECT cat.summary
        FROM coding_agent_turns cat
        JOIN execution_processes ep ON ep.id = cat.execution_process_id
        JOIN sessions s ON s.id = ep.session_id
        JOIN workspaces w ON w.id = s.workspace_id
        WHERE w.task_id = ?
          AND ep.run_reason = 'codingagent'
          AND ep.dropped = FALSE
          AND cat.summary IS NOT NULL
          AND trim(cat.summary) <> ''
        ORDER BY ep.created_at DESC
        LIMIT 1
    "#;

    let summary = sqlx::query_scalar::<_, String>(query)
        .bind(task_id)
        .fetch_optional(&deployment.db().pool)
        .await?;

    Ok(summary.and_then(|text| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }))
}

pub(crate) async fn call_llm_judge_with_context(
    context_title: &str,
    context_description: Option<&str>,
    expected_answer: &str,
    acp_answer: &str,
) -> Result<JudgeTaskResponse, ApiError> {
    let config = AzureOpenAiJudgeConfig::from_env()?;

    let system_prompt = r#"You are an impartial software-delivery judge.
Compare the expected answer against the ACP answer and decide if ACP satisfied the ticket.
Return JSON only (no markdown fences) with:
{
  "verdict": "pass" | "fail" | "needs_review",
  "score": number from 0 to 100,
  "summary": short explanation,
  "matched_points": string[],
  "missing_points": string[],
  "incorrect_points": string[]
}"#;

    let task_description = context_description.unwrap_or("(none)");
    let user_prompt = format!(
        "Task title:\n{}\n\nTask description:\n{}\n\nExpected answer:\n{}\n\nACP answer:\n{}\n\nJudge strictly against the expected answer.",
        context_title, task_description, expected_answer, acp_answer
    );

    let payload = AzureChatCompletionsRequest {
        messages: vec![
            AzureChatMessage {
                role: "system",
                content: system_prompt,
            },
            AzureChatMessage {
                role: "user",
                content: &user_prompt,
            },
        ],
        temperature: 0.0,
        max_tokens: 900,
        response_format: AzureResponseFormat {
            format_type: "json_object",
        },
    };

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|_| {
            ApiError::BadRequest("Failed to initialize LLM judge HTTP client".to_string())
        })?;

    let response = client
        .post(config.request_url())
        .header("api-key", &config.api_key)
        .json(&payload)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!("LLM judge request failed: {}", err);
            ApiError::BadRequest("Failed to call Azure OpenAI for LLM judge".to_string())
        })?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "No response body".to_string());
        tracing::warn!("LLM judge failed with status {} and body {}", status, body);
        return Err(ApiError::BadRequest(format!(
            "LLM judge request failed with status {}.",
            status
        )));
    }

    let response_json = response
        .json::<AzureChatCompletionsResponse>()
        .await
        .map_err(|_| ApiError::BadRequest("Invalid response from LLM judge model".to_string()))?;

    let raw_content = response_json
        .choices
        .first()
        .and_then(|choice| extract_content_from_message(&choice.message.content))
        .ok_or_else(|| ApiError::BadRequest("LLM judge returned no content".to_string()))?;

    let json_payload = extract_json_object(&raw_content).ok_or_else(|| {
        ApiError::BadRequest("LLM judge returned malformed JSON content".to_string())
    })?;

    let parsed: Value = serde_json::from_str(&json_payload)
        .map_err(|_| ApiError::BadRequest("LLM judge returned invalid JSON payload".to_string()))?;

    let verdict = parse_judge_verdict(parsed.get("verdict").and_then(Value::as_str));
    let score = parse_judge_score(parsed.get("score"), &verdict);
    let summary = parsed
        .get("summary")
        .and_then(Value::as_str)
        .or_else(|| parsed.get("reasoning").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("No summary returned by judge")
        .to_string();
    let matched_points = parse_string_array(
        parsed
            .get("matched_points")
            .or_else(|| parsed.get("matches")),
    );
    let missing_points = parse_string_array(
        parsed
            .get("missing_points")
            .or_else(|| parsed.get("missing")),
    );
    let incorrect_points = parse_string_array(
        parsed
            .get("incorrect_points")
            .or_else(|| parsed.get("issues"))
            .or_else(|| parsed.get("problems")),
    );

    Ok(JudgeTaskResponse {
        verdict,
        score,
        summary,
        matched_points,
        missing_points,
        incorrect_points,
        expected_answer: expected_answer.to_string(),
        acp_answer: acp_answer.to_string(),
        model: config.deployment_name,
    })
}

pub async fn judge_task_with_llm(
    Extension(task): Extension<Task>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<JudgeTaskRequest>,
) -> Result<ResponseJson<ApiResponse<JudgeTaskResponse>>, ApiError> {
    if !matches!(task.status, TaskStatus::InReview | TaskStatus::Done) {
        return Err(ApiError::BadRequest(
            "LLM judge is only available for tasks in In Review or Done status.".to_string(),
        ));
    }

    let expected_answer = payload.expected_answer.trim().to_string();
    if expected_answer.is_empty() {
        return Err(ApiError::BadRequest(
            "Expected answer is required for LLM judge.".to_string(),
        ));
    }

    let acp_answer = if let Some(acp_answer) = payload.acp_answer {
        let trimmed = acp_answer.trim().to_string();
        if trimmed.is_empty() {
            latest_acp_summary_for_task(&deployment, task.id)
                .await?
                .ok_or_else(|| {
                    ApiError::BadRequest(
                        "ACP answer is empty and no ACP summary was found for this task."
                            .to_string(),
                    )
                })?
        } else {
            trimmed
        }
    } else {
        latest_acp_summary_for_task(&deployment, task.id)
            .await?
            .ok_or_else(|| {
                ApiError::BadRequest(
                    "ACP answer is required. Provide it manually, or run ACP at least once for this task."
                        .to_string(),
                )
            })?
    };

    let response = call_llm_judge_with_context(
        &task.title,
        task.description.as_deref(),
        &expected_answer,
        &acp_answer,
    )
    .await?;
    Ok(ResponseJson(ApiResponse::success(response)))
}

pub async fn create_task(
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<CreateTask>,
) -> Result<ResponseJson<ApiResponse<Task>>, ApiError> {
    let id = Uuid::new_v4();

    tracing::debug!(
        "Creating task '{}' in project {}",
        payload.title,
        payload.project_id
    );

    let task = Task::create(&deployment.db().pool, &payload, id).await?;

    if let Some(image_ids) = &payload.image_ids {
        TaskImage::associate_many_dedup(&deployment.db().pool, task.id, image_ids).await?;
    }

    deployment
        .track_if_analytics_allowed(
            "task_created",
            serde_json::json!({
            "task_id": task.id.to_string(),
            "project_id": payload.project_id,
            "has_description": task.description.is_some(),
            "has_images": payload.image_ids.is_some(),
            }),
        )
        .await;

    Ok(ResponseJson(ApiResponse::success(task)))
}

#[derive(Debug, Serialize, Deserialize, TS)]
pub struct LinkedIssueInfo {
    pub remote_project_id: Uuid,
    pub issue_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize, TS)]
pub struct CreateAndStartTaskRequest {
    pub task: CreateTask,
    pub executor_profile_id: ExecutorProfileId,
    pub repos: Vec<WorkspaceRepoInput>,
    pub linked_issue: Option<LinkedIssueInfo>,
}

struct ImportedImage {
    image_id: Uuid,
    attachment_id: Uuid,
    vibe_path: String,
}

/// Downloads attachments from a remote issue and stores them in the local cache.
async fn import_issue_attachments(
    client: &RemoteClient,
    image_service: &ImageService,
    issue_id: Uuid,
) -> anyhow::Result<Vec<ImportedImage>> {
    let response = client.list_issue_attachments(issue_id).await?;

    let mut imported = Vec::new();

    for entry in response.attachments {
        // Only import image types
        let is_image = entry
            .attachment
            .mime_type
            .as_ref()
            .is_some_and(|m| m.starts_with("image/"));
        if !is_image {
            continue;
        }

        let file_url = match &entry.file_url {
            Some(url) => url,
            None => {
                tracing::warn!(
                    "No file_url for attachment {}, skipping",
                    entry.attachment.id
                );
                continue;
            }
        };
        let bytes = match client.download_from_url(file_url).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(
                    "Failed to download attachment {}: {}",
                    entry.attachment.id,
                    e
                );
                continue;
            }
        };

        let image = match image_service
            .store_image(&bytes, &entry.attachment.original_name)
            .await
        {
            Ok(img) => img,
            Err(e) => {
                tracing::warn!(
                    "Failed to store imported image '{}': {}",
                    entry.attachment.original_name,
                    e
                );
                continue;
            }
        };

        let vibe_path = format!("{}/{}", utils::path::VIBE_IMAGES_DIR, image.file_path);

        imported.push(ImportedImage {
            image_id: image.id,
            attachment_id: entry.attachment.id,
            vibe_path,
        });
    }

    Ok(imported)
}

pub async fn create_task_and_start(
    State(deployment): State<DeploymentImpl>,
    Json(mut payload): Json<CreateAndStartTaskRequest>,
) -> Result<ResponseJson<ApiResponse<TaskWithAttemptStatus>>, ApiError> {
    if payload.repos.is_empty() {
        return Err(ApiError::BadRequest(
            "At least one repository is required".to_string(),
        ));
    }

    let pool = &deployment.db().pool;

    // Import images from linked remote issue before creating the task,
    // so the description and image_ids are complete from the start.
    if let Some(linked_issue) = &payload.linked_issue
        && let Ok(client) = deployment.remote_client()
    {
        match import_issue_attachments(&client, deployment.image(), linked_issue.issue_id).await {
            Ok(imported) if !imported.is_empty() => {
                // Replace attachment:// references with local .vibe-images/ paths
                if let Some(desc) = &mut payload.task.description {
                    for img in &imported {
                        let placeholder = format!("attachment://{}", img.attachment_id);
                        *desc = desc.replace(&placeholder, &img.vibe_path);
                    }
                }

                let imported_ids: Vec<Uuid> = imported.iter().map(|i| i.image_id).collect();
                match &mut payload.task.image_ids {
                    Some(ids) => ids.extend(imported_ids),
                    None => payload.task.image_ids = Some(imported_ids),
                }

                tracing::info!(
                    "Imported {} images from issue {}",
                    imported.len(),
                    linked_issue.issue_id
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    "Failed to import issue attachments for issue {}: {}",
                    linked_issue.issue_id,
                    e
                );
            }
        }
    }

    let task_id = Uuid::new_v4();
    let task = Task::create(pool, &payload.task, task_id).await?;

    if let Some(image_ids) = &payload.task.image_ids {
        TaskImage::associate_many_dedup(pool, task.id, image_ids).await?;
    }

    deployment
        .track_if_analytics_allowed(
            "task_created",
            serde_json::json!({
                "task_id": task.id.to_string(),
                "project_id": task.project_id,
                "has_description": task.description.is_some(),
                "has_images": payload.task.image_ids.is_some(),
            }),
        )
        .await;

    let attempt_id = Uuid::new_v4();
    let git_branch_name = deployment
        .container()
        .git_branch_from_workspace(&attempt_id, &task.title)
        .await;

    // Compute agent_working_dir based on repo count:
    // - Single repo: join repo name with default_working_dir (if set), or just repo name
    // - Multiple repos: use None (agent runs in workspace root)
    let agent_working_dir = if payload.repos.len() == 1 {
        let repo = Repo::find_by_id(pool, payload.repos[0].repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;
        match repo.default_working_dir {
            Some(subdir) => {
                let path = PathBuf::from(&repo.name).join(&subdir);
                Some(path.to_string_lossy().to_string())
            }
            None => Some(repo.name),
        }
    } else {
        None
    };

    let workspace = Workspace::create(
        pool,
        &CreateWorkspace {
            branch: git_branch_name,
            agent_working_dir,
        },
        attempt_id,
        task.id,
    )
    .await?;

    let workspace_repos: Vec<CreateWorkspaceRepo> = payload
        .repos
        .iter()
        .map(|r| CreateWorkspaceRepo {
            repo_id: r.repo_id,
            target_branch: r.target_branch.clone(),
        })
        .collect();
    WorkspaceRepo::create_many(&deployment.db().pool, workspace.id, &workspace_repos).await?;

    let is_attempt_running = deployment
        .container()
        .start_workspace(&workspace, payload.executor_profile_id.clone())
        .await
        .inspect_err(|err| tracing::error!("Failed to start task attempt: {}", err))
        .is_ok();
    deployment
        .track_if_analytics_allowed(
            "task_attempt_started",
            serde_json::json!({
                "task_id": task.id.to_string(),
                "executor": &payload.executor_profile_id.executor,
                "variant": &payload.executor_profile_id.variant,
                "workspace_id": workspace.id.to_string(),
            }),
        )
        .await;

    let task = Task::find_by_id(pool, task.id)
        .await?
        .ok_or(ApiError::Database(SqlxError::RowNotFound))?;

    tracing::info!("Started attempt for task {}", task.id);
    Ok(ResponseJson(ApiResponse::success(TaskWithAttemptStatus {
        task,
        has_in_progress_attempt: is_attempt_running,
        last_attempt_failed: false,
        executor: payload.executor_profile_id.executor.to_string(),
    })))
}

pub async fn update_task(
    Extension(existing_task): Extension<Task>,
    State(deployment): State<DeploymentImpl>,

    Json(payload): Json<UpdateTask>,
) -> Result<ResponseJson<ApiResponse<Task>>, ApiError> {
    // Use existing values if not provided in update
    let title = payload.title.unwrap_or(existing_task.title);
    let description = match payload.description {
        Some(s) if s.trim().is_empty() => None, // Empty string = clear description
        Some(s) => Some(s),                     // Non-empty string = update description
        None => existing_task.description,      // Field omitted = keep existing
    };
    let status = payload.status.unwrap_or(existing_task.status);
    let parent_workspace_id = payload
        .parent_workspace_id
        .or(existing_task.parent_workspace_id);

    let task = Task::update(
        &deployment.db().pool,
        existing_task.id,
        existing_task.project_id,
        title,
        description,
        status,
        parent_workspace_id,
    )
    .await?;

    if let Some(image_ids) = &payload.image_ids {
        TaskImage::delete_by_task_id(&deployment.db().pool, task.id).await?;
        TaskImage::associate_many_dedup(&deployment.db().pool, task.id, image_ids).await?;
    }

    Ok(ResponseJson(ApiResponse::success(task)))
}

pub async fn delete_task(
    Extension(task): Extension<Task>,
    State(deployment): State<DeploymentImpl>,
) -> Result<(StatusCode, ResponseJson<ApiResponse<()>>), ApiError> {
    let pool = &deployment.db().pool;

    // Gather task attempts data needed for background cleanup
    let attempts = Workspace::fetch_all(pool, Some(task.id))
        .await
        .map_err(|e| {
            tracing::error!("Failed to fetch task attempts for task {}: {}", task.id, e);
            ApiError::Workspace(e)
        })?;

    // Stop any running execution processes before deletion
    for workspace in &attempts {
        deployment.container().try_stop(workspace, true).await;
    }

    let repositories = WorkspaceRepo::find_unique_repos_for_task(pool, task.id).await?;

    // Collect workspace directories that need cleanup
    let workspace_dirs: Vec<PathBuf> = attempts
        .iter()
        .filter_map(|attempt| attempt.container_ref.as_ref().map(PathBuf::from))
        .collect();

    // Use a transaction to ensure atomicity: either all operations succeed or all are rolled back
    let mut tx = pool.begin().await?;

    // Nullify parent_workspace_id for all child tasks before deletion
    // This breaks parent-child relationships to avoid foreign key constraint violations
    let mut total_children_affected = 0u64;
    for attempt in &attempts {
        let children_affected =
            Task::nullify_children_by_workspace_id(&mut *tx, attempt.id).await?;
        total_children_affected += children_affected;
    }

    // Delete task from database (FK CASCADE will handle task_attempts)
    let rows_affected = Task::delete(&mut *tx, task.id).await?;

    if rows_affected == 0 {
        return Err(ApiError::Database(SqlxError::RowNotFound));
    }

    // Commit the transaction - if this fails, all changes are rolled back
    tx.commit().await?;

    if total_children_affected > 0 {
        tracing::info!(
            "Nullified {} child task references before deleting task {}",
            total_children_affected,
            task.id
        );
    }

    deployment
        .track_if_analytics_allowed(
            "task_deleted",
            serde_json::json!({
                "task_id": task.id.to_string(),
                "project_id": task.project_id.to_string(),
                "attempt_count": attempts.len(),
            }),
        )
        .await;

    let task_id = task.id;
    let pool = pool.clone();
    tokio::spawn(async move {
        tracing::info!(
            "Starting background cleanup for task {} ({} workspaces, {} repos)",
            task_id,
            workspace_dirs.len(),
            repositories.len()
        );

        for workspace_dir in &workspace_dirs {
            if let Err(e) = WorkspaceManager::cleanup_workspace(workspace_dir, &repositories).await
            {
                tracing::error!(
                    "Background workspace cleanup failed for task {} at {}: {}",
                    task_id,
                    workspace_dir.display(),
                    e
                );
            }
        }

        match Repo::delete_orphaned(&pool).await {
            Ok(count) if count > 0 => {
                tracing::info!("Deleted {} orphaned repo records", count);
            }
            Err(e) => {
                tracing::error!("Failed to delete orphaned repos: {}", e);
            }
            _ => {}
        }

        tracing::info!("Background cleanup completed for task {}", task_id);
    });

    // Return 202 Accepted to indicate deletion was scheduled
    Ok((StatusCode::ACCEPTED, ResponseJson(ApiResponse::success(()))))
}

pub fn router(deployment: &DeploymentImpl) -> Router<DeploymentImpl> {
    let task_actions_router = Router::new()
        .route("/", put(update_task))
        .route("/", delete(delete_task));

    let task_id_router = Router::new()
        .route("/", get(get_task))
        .route("/llm-judge", post(judge_task_with_llm))
        .merge(task_actions_router)
        .layer(from_fn_with_state(deployment.clone(), load_task_middleware));

    let inner = Router::new()
        .route("/", get(get_tasks).post(create_task))
        .route("/stream/ws", get(stream_tasks_ws))
        .route("/create-and-start", post(create_task_and_start))
        .nest("/{task_id}", task_id_router);

    // mount under /projects/:project_id/tasks
    Router::new().nest("/tasks", inner)
}
