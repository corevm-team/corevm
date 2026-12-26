//! Static portal delivery shared by standalone and cluster deployments.
use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::IntoResponse,
    Router,
};
use std::path::PathBuf;
use tower::ServiceExt;
use tower_http::services::{ServeDir, ServeFile};

pub fn mount(api: Router, directory: PathBuf) -> Router {
    let index = ServeFile::new(directory.join("index.html"));
    // ServeDir::not_found_service forces a 404 even when the file is present.
    // Restrict the HTML fallback to the portal namespaces in vmm-ui/src/App.tsx.
    let pages = tower::service_fn(move |request: Request<Body>| {
        let index = index.clone();
        async move {
            let section = request.uri().path().split('/').nth(1).unwrap_or_default();
            if matches!(
                section,
                "cluster"
                    | "machines"
                    | "networks"
                    | "operations"
                    | "settings"
                    | "storage"
                    | "vms"
                    | "login"
                    | "terminal"
            ) {
                index
                    .oneshot(request)
                    .await
                    .map(IntoResponse::into_response)
            } else {
                Ok(StatusCode::NOT_FOUND.into_response())
            }
        }
    });
    api.fallback_service(ServeDir::new(directory).fallback(pages))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, routing::get};

    #[tokio::test]
    async fn direct_links_preserve_html_status_without_hiding_missing_files_or_api_routes() {
        let dir = std::env::temp_dir().join(format!("vmm-ui-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("index.html"), "portal").unwrap();
        let app = mount(
            Router::new().route("/api/live", get(|| async { "live" })),
            dir.clone(),
        );
        for (path, status, content) in [
            ("/cluster/setup", 200, "portal"),
            ("/cluster/hosts/add?cluster=1", 200, "portal"),
            ("/operations/tasks?id=test", 200, "portal"),
            ("/vms/123", 200, "portal"),
            ("/api/live", 200, "live"),
            ("/api/missing", 404, ""),
            ("/agent/unknown", 404, ""),
            ("/assets/missing.js", 404, ""),
            ("/icons/unknown.png", 404, ""),
        ] {
            let reply = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(reply.status(), status, "{path}");
            assert_eq!(
                to_bytes(reply.into_body(), 1024).await.unwrap(),
                content,
                "{path}"
            );
        }
        std::fs::remove_file(dir.join("index.html")).unwrap();
        assert_eq!(
            app.oneshot(Request::get("/login").body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            404
        );
        std::fs::remove_dir(dir).unwrap();
    }
}
