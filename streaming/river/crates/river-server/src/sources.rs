//! Named source registry shared by environment configuration and the HTTP API.
use super::*;
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum S3Kind {
    S3,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum FilesystemKind {
    Filesystem,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FilesystemInput {
    #[serde(rename = "type")]
    pub kind: FilesystemKind,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub path: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum SourceInput {
    Filesystem(FilesystemInput),
    S3(S3SourceInput),
}

impl SourceInput {
    pub fn id(&self) -> &str {
        match self {
            Self::Filesystem(s) => &s.id,
            Self::S3(s) => &s.id,
        }
    }
}

#[derive(Clone)]
pub(super) enum Connection {
    Filesystem(FilesystemInput),
    S3(S3Source),
}

impl Connection {
    pub fn build(input: &SourceInput) -> anyhow::Result<Self> {
        match input {
            SourceInput::S3(s) => Ok(Self::S3(source_from_input(s)?)),
            SourceInput::Filesystem(s) => {
                anyhow::ensure!(valid_s3_id(&s.id), "Invalid filesystem source ID");
                anyhow::ensure!(
                    s.path.is_absolute(),
                    "Filesystem source path must be absolute"
                );
                let mut s = s.clone();
                s.path = s
                    .path
                    .canonicalize()
                    .context("Filesystem source directory is unavailable")?;
                anyhow::ensure!(s.path.is_dir(), "Filesystem source must be a directory");
                if let Some(cache) = std::env::var_os("RIVER_LOCAL_SOURCE_CACHE_ROOT") {
                    // Resolve the existing ancestor even before cache initialization.
                    let cache = std::path::absolute(cache)?;
                    let ancestor = cache
                        .ancestors()
                        .find(|p| p.exists())
                        .context("Invalid source cache path")?;
                    let cache = ancestor.canonicalize()?.join(cache.strip_prefix(ancestor)?);
                    anyhow::ensure!(
                        !cache.starts_with(&s.path) && !s.path.starts_with(cache),
                        "Source cache and filesystem source must be separate"
                    );
                }
                Ok(Self::Filesystem(s))
            }
        }
    }

    pub fn input(&self) -> SourceInput {
        match self {
            Self::Filesystem(s) => SourceInput::Filesystem(s.clone()),
            Self::S3(s) => SourceInput::S3(s.connection.clone()),
        }
    }

    fn view(&self, legacy: bool) -> serde_json::Value {
        match self {
            Self::Filesystem(s) => serde_json::to_value(s).unwrap(),
            Self::S3(s) => {
                let mut value = serde_json::json!({"id":s.id,"name":s.name,"endpoint":s.endpoint,
                    "bucket":s.bucket,"region":s.region,"prefix":s.prefix,"credentialsStored":true,
                    "credentialsReturned":false,"maxRetries":s.connection.max_retries.unwrap_or(2)});
                if !legacy {
                    value["type"] = "s3".into();
                }
                value
            }
        }
    }
}

pub(super) async fn list(State(state): State<AppState>) -> Response {
    listings(&state, false).await
}
pub(super) async fn list_s3(State(state): State<AppState>) -> Response {
    listings(&state, true).await
}

async fn listings(state: &AppState, legacy: bool) -> Response {
    let sources = state.sources.read().await;
    let mut values = sources
        .values()
        .filter(|s| !legacy || matches!(s, Connection::S3(_)))
        .map(|s| s.view(legacy))
        .collect::<Vec<_>>();
    values.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Json(values).into_response()
}

pub(super) async fn add(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<SourceInput>,
) -> Response {
    change(&state, &headers, input.id(), Some(&input), false).await
}
pub(super) async fn add_s3(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<S3SourceInput>,
) -> Response {
    let input = SourceInput::S3(input);
    change(&state, &headers, input.id(), Some(&input), true).await
}
pub(super) async fn remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    change(&state, &headers, &id, None, false).await
}
pub(super) async fn remove_s3(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    change(&state, &headers, &id, None, true).await
}

async fn change(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    input: Option<&SourceInput>,
    legacy: bool,
) -> Response {
    let _configuration = state.configuration_lock.lock().await;
    let sources = state.sources.read().await;
    let existing_fs = matches!(sources.get(id), Some(Connection::Filesystem(_)));
    if legacy && existing_fs && input.is_some() {
        return errors::reply(
            StatusCode::CONFLICT,
            "source_id_in_use",
            "Source ID belongs to a filesystem source",
            serde_json::json!({}),
        );
    }
    if input.is_none() && (!sources.contains_key(id) || (legacy && existing_fs)) {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({"code":if legacy {"s3_source_not_found"} else {"source_not_found"}}))).into_response();
    }
    if existing_fs || matches!(input, Some(SourceInput::Filesystem(_))) {
        if let Some(error) = settings_api::require_admin(headers) {
            return error;
        }
    }
    let mut next = sources.clone();
    drop(sources);
    let response = if let Some(input) = input {
        if !next.contains_key(id) && next.len() >= 100 {
            return errors::reply(
                StatusCode::CONFLICT,
                if legacy {
                    "s3_source_limit"
                } else {
                    "source_limit"
                },
                "At most 100 connections are supported.",
                serde_json::json!({}),
            );
        }
        let input = input.clone();
        let source = match tokio::task::spawn_blocking(move || Connection::build(&input))
            .await
            .context("source setup interrupted")
            .and_then(|s| s)
        {
            Ok(source) => source,
            Err(error) => {
                return errors::reply(
                    StatusCode::BAD_REQUEST,
                    if legacy {
                        "invalid_s3_source"
                    } else {
                        "invalid_source"
                    },
                    error.to_string(),
                    serde_json::json!({"sourceId":id}),
                );
            }
        };
        let view = source.view(legacy);
        next.insert(id.to_owned(), source);
        Json(view).into_response()
    } else {
        next.remove(id);
        StatusCode::NO_CONTENT.into_response()
    };
    let _load = state.source_load_lock.write().await;
    if source_connections::save(id, next.get(id)).is_err() {
        return errors::reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            "source_settings_persistence_failed",
            "Could not persist source settings",
            serde_json::json!({}),
        );
    }
    *state.sources.write().await = next;
    read_policy::reset(id);
    state.assets.write().await.retain(|key, asset| {
        remote_asset_key(&key.0).is_none_or(|(source, _)| source != id)
            && asset
                .source
                .as_ref()
                .and_then(|s| s.remote.as_ref())
                .is_none_or(|r| r.source_id != id)
    });
    response
}
