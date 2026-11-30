#![cfg(feature = "hardened")]
use edgelink_web::WebServer;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn hardened_editor_refuses_wildcard_and_accepts_loopback() {
    let token = CancellationToken::new();
    let config = config::Config::default();
    let server = WebServer::new(std::env::temp_dir(), token.clone(), &config);
    let error = server.spawn("0.0.0.0:0".parse().unwrap(), token.clone()).await.unwrap_err();
    assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::PermissionDenied);
    let server = WebServer::new(std::env::temp_dir(), token.clone(), &config);
    let listener = server.spawn("127.0.0.1:0".parse().unwrap(), token.clone()).await.unwrap();
    token.cancel();
    listener.await.unwrap();
}
