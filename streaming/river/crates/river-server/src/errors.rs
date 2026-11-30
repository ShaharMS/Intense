//! One error contract, including extractor, static-service and router rejections.
use axum::{body::{Body,to_bytes},extract::Request,http::{StatusCode,header},middleware::Next,response::{Response,IntoResponse},Json};
use serde_json::{Value,json};

#[derive(Clone)]
pub struct TileFailure(pub Value);

pub fn reply(status:StatusCode,code:&str,message:impl Into<String>,details:Value)->Response {
    (status,Json(json!({"code":code,"message":message.into(),"details":details}))).into_response()
}

fn explanation(code:&str,status:StatusCode)->&str {
    match code {
        "unauthorized"=>"A valid Authorization: Bearer <RIVER_ADMIN_TOKEN> header is required for this operation.",
        "invalid_s3_source"=>"Invalid S3 connection. Supply a valid id, bucket, region, endpoint and credential configuration.",
        "s3_source_not_found"=>"The requested S3 connection does not exist. List /api/s3/sources and select a connected source ID.",
        "metadata_mismatch"=>"Supplied width, height or bitDepth does not match the JPEG 2000 header. Omit these hints or use the actual image dimensions.",
        "object_outside_source_prefix"=>"The object key is outside the configured S3 source prefix. Use a key within that prefix.",
        "invalid_search_cursor"=>"The search cursor is invalid or belongs to a different search. Restart the search without a cursor.",
        "source_prepare_worker_failed"=>"The source-preparation worker stopped unexpectedly. Check the server logs using the request ID and retry.",
        "decode_worker_failed"=>"The decode worker terminated before returning an image. Check the server logs for the worker failure and retry.",
        "encoding_settings_persistence_failed"=>"Could not persist encoding settings. Check write access and free space for the River configuration volume.",
        "asset_not_found"=>"The requested image is unavailable. List /api/assets or use a connected S3 locator.",
        _=>match status.as_u16() {
            400|422=>"The request contains invalid parameters. Check the endpoint schema in /docs.",
            401=>"Authentication is required for this operation.",
            404=>"No endpoint or static resource exists at this path. Check the URL and /docs.",
            405=>"This HTTP method is not supported at this path. Check the Allow header or /docs.",
            413=>"The request body exceeds the allowed size. Send a smaller request.",
            415=>"Unsupported request content type. JSON endpoints require Content-Type: application/json.",
            503=>"The requested service is unavailable. Check runtime driver availability and server readiness.",
            _=>"The operation failed. Use the request ID to locate the server diagnostic.",
        }
    }
}

pub async fn normalize(request:Request,next:Next)->Response {
    use tracing::Instrument;
    let started = std::time::Instant::now();
    let route = request.extensions().get::<axum::extract::MatchedPath>().map_or("unmatched route", |path| path.as_str()).to_owned();
    let path=request.uri().path().to_owned(); // Used only in the existing error response.
    let wmts_uri=(route=="/wmts").then(||request.uri().clone());
    let method=request.method().to_string();
    let request_id=uuid::Uuid::new_v4().to_string();
    let span = tracing::error_span!(crate::console_log::REQUEST_SPAN, %request_id, %route);
    let response=next.run(request).instrument(span).await;
    if method == "GET" && matches!(route.as_str(), "/wmts" | "/streamer/v1/{z}/{x}/{y}/{file}" | "/api/maps/{layer}/{z}/{x}/{y}") {
        use axum::body::HttpBody;
        if response.status().is_success() && response.headers().get(header::CONTENT_TYPE)
            .is_some_and(|v| v.as_bytes().starts_with(b"image/")) {
            crate::diagnostics::record_tile(response.body().size_hint().exact());
        }
    }
    if !response.status().is_client_error() && !response.status().is_server_error() {
        crate::console_log::summarize(&response, &request_id, &route, &method, "", started);
        return response;
    }
    let (mut parts,body)=response.into_parts();
    let bytes=to_bytes(body,1024*1024).await.unwrap_or_default();
    let mut payload=serde_json::from_slice::<Value>(&bytes).ok().filter(Value::is_object).unwrap_or_else(||json!({}));
    let default_code=match parts.status.as_u16() {400=>"invalid_request",404=>"route_not_found",405=>"method_not_allowed",413=>"request_too_large",415=>"unsupported_content_type",422=>"invalid_request_body",_=>"request_failed"};
    let code=payload.get("code").and_then(Value::as_str).unwrap_or(default_code).to_owned();
    let message=payload.get("message").and_then(Value::as_str).filter(|v|!v.trim().is_empty()).map(str::to_owned)
        .or_else(||std::str::from_utf8(&bytes).ok().filter(|text|!text.trim().is_empty() && !text.trim_start().starts_with('{')).map(str::to_owned))
        .unwrap_or_else(||explanation(&code,parts.status).to_owned());
    if parts.extensions.get::<TileFailure>().is_none() && (wmts_uri.is_some() || code.contains("header_failed") || code.contains("header_worker_failed")) {
        let mut details = payload.get("details").filter(|v| v.is_object()).cloned().unwrap_or_else(||json!({}));
        details["release"]=json!(option_env!("RIVER_BUILD_VERSION").unwrap_or("development"));
        if let Some(uri)=wmts_uri {
            if let Ok(mut query)=axum::extract::Query::<std::collections::BTreeMap<String,String>>::try_from_uri(&uri) {
                query.retain(|key,_| matches!(key.as_str(),"SERVICE"|"REQUEST"|"VERSION"|"STYLE"|"LAYER"|"TILEMATRIXSET"|"TILEMATRIX"|"TILEROW"|"TILECOL"|"LAYERS"|"FORMAT"|"DRIVER"|"EDGE"|"edge"));
                details["replay"]=json!(query.0);
            }
        }
        parts.extensions.insert(TileFailure(details));
    }
    if let Some(failure)=parts.extensions.get::<TileFailure>() {
        if !payload["details"].is_object() {payload["details"]=json!({});}
        if let (Some(out),Some(extra))=(payload["details"].as_object_mut(),failure.0.as_object()) {
            out.extend(extra.clone());
        }
        // The summary layer reads this extension even when verbose events are filtered.
        let mut chars=message.chars();
        let mut reason:String=chars.by_ref().take(16384).collect();
        if chars.next().is_some() { reason.push_str(" [diagnostic truncated]"); }
        parts.extensions.insert(crate::console_log::FailureReason(reason));
    }
    payload["code"]=json!(code);payload["message"]=json!(message);
    payload["status"]=json!(parts.status.as_u16());payload["path"]=json!(path);payload["method"]=json!(method);payload["requestId"]=json!(request_id);
    if payload.get("details").is_some_and(|v|v.as_object().is_some_and(|d|d.is_empty())) {payload.as_object_mut().unwrap().remove("details");}
    parts.headers.remove(header::CONTENT_LENGTH);parts.headers.remove(header::CONTENT_ENCODING);
    parts.headers.insert(header::CONTENT_TYPE,header::HeaderValue::from_static("application/json"));
    parts.headers.insert(header::CACHE_CONTROL,header::HeaderValue::from_static("no-store"));
    parts.headers.insert("x-river-request-id",header::HeaderValue::from_str(&request_id).unwrap());
    let response = Response::from_parts(parts,Body::from(serde_json::to_vec(&payload).unwrap()));
    crate::console_log::summarize(&response, &request_id, &route, &method, &code, started);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn every_known_code_has_actionable_message() {
        for code in ["unauthorized","invalid_s3_source","s3_source_not_found","metadata_mismatch","object_outside_source_prefix","invalid_search_cursor","decode_worker_failed","source_prepare_worker_failed","encoding_settings_persistence_failed","asset_not_found"] {
            assert!(explanation(code,StatusCode::BAD_REQUEST).len()>40);
        }
    }
}

pub fn resource_reply(error: &anyhow::Error) -> Option<Response> {
    if let Some(timeout) = error.downcast_ref::<crate::resources::AdmissionTimeout>() {
        return Some(reply(StatusCode::SERVICE_UNAVAILABLE, "memory_admission_timeout",
            timeout.to_string(), serde_json::json!({})));
    }
    let scratch = error.chain().find_map(|cause| {
        cause.downcast_ref::<crate::storage_mode::Unavailable>().or_else(|| {
            cause.downcast_ref::<std::io::Error>()?.get_ref()?.downcast_ref()
        })
    })?;
    Some(reply(StatusCode::SERVICE_UNAVAILABLE, "decoder_ram_scratch_unavailable",
        scratch.to_string(), serde_json::json!({"diskFallbackAllowed":false})))
}
