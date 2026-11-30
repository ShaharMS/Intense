use axum::{http::header, response::{Html, IntoResponse}};
pub async fn spec() -> impl IntoResponse {
    static SPEC: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let spec=SPEC.get_or_init(|| {
        let mut value: serde_json::Value=serde_json::from_str(include_str!("../../../../deploy/openapi.json")).expect("embedded OpenAPI is valid");
        if let Some(version)=option_env!("RIVER_BUILD_VERSION") {value["info"]["version"]=version.into();}
        serde_json::to_string(&value).expect("OpenAPI serializes")
    });
    ([(header::CONTENT_TYPE, "application/json")], spec.as_str())
}
pub async fn ui() -> Html<&'static str> { Html(include_str!("../../../../deploy/swagger/index.html")) }

#[cfg(test)]
mod tests {
    #[test]
    fn specification_covers_public_routes() {
        let spec: serde_json::Value = serde_json::from_str(include_str!("../../../../deploy/openapi.json")).unwrap();
        for route in ["/ws", "/ws/tiles", "/api/ws-capabilities"] {
            assert!(spec["paths"].get(route).is_none(), "retired route {route}");
        }
        for route in ["/api/tiles/{image}", "/health", "/api/assets/{asset_id}/manifest", "/api/drivers", "/api/settings", "/api/throughput", "/api/caching", "/api/formats", "/api/cache/ht", "/wmts", "/api/sources", "/api/sources/{source_id}", "/api/s3/sources", "/api/s3/sources/{source_id}", ] {
            assert!(spec["paths"].get(route).is_some(), "undocumented route {route}");
        }
        let paths = spec["paths"].as_object().unwrap();
        assert_eq!(paths.keys().filter(|key| key.starts_with("/api/settings")).count(), 1);
        for (path, methods) in paths {
            for (method, op) in methods.as_object().unwrap() {
                if method == "parameters" { continue; }
                let tags = op["tags"].as_array().expect("every operation needs a Swagger group");
                assert_eq!(tags.len(), 1, "{method} {path}");
                assert!(spec["tags"].as_array().unwrap().iter().any(|t| t["name"] == tags[0]));
            }
        }
        for path in ["/wmts", "/api/tiles/{image}", "/streamer/v1/{z}/{x}/{y}/tile.{ext}"] {
            assert_eq!(paths[path]["get"]["tags"], serde_json::json!(["Tiles"]));
        }
    }
}
