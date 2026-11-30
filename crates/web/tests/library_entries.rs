use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use edgelink_web::WebServer;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

#[tokio::test]
async fn nested_library_entry_round_trips_through_the_router() {
    let root = std::env::temp_dir().join(format!("edgelink-library-{}", uuid::Uuid::new_v4()));
    let cancel = CancellationToken::new();
    let server = WebServer::new(root.clone(), cancel.clone(), &config::Config::default());
    let uri = "/library/scripts/samples/hello.txt";
    let app = server.router();
    let response = app.clone().oneshot(Request::post(uri).body(Body::from("hello")).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = app.oneshot(Request::get(uri).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/plain");
    assert_eq!(to_bytes(response.into_body(), 128).await.unwrap().as_ref(), b"hello");
    cancel.cancel();
    std::fs::remove_dir_all(root).unwrap();
}
