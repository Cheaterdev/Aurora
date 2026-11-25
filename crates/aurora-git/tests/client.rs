//! The Aurora client against a stand-in server: rate limits and an absent server.

use aurora_git::aurora::{Aurora, Fail};
use aurora_git::config::Secret;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Answers each connection with the next canned response, then stops.
async fn fake(responses: Vec<&'static str>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    tokio::spawn(async move {
        for response in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = [0_u8; 4096];
            let _ = stream.read(&mut buffer).await;
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    addr
}

const LIMITED: &str = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\n\
                       Connection: close\r\nContent-Length: 2\r\n\r\n{}";
const FINE: &str = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 8\r\n\r\n{\"a\": 1}";

#[tokio::test]
async fn a_short_retry_after_is_honoured_and_the_call_succeeds() {
    let addr = fake(vec![LIMITED, LIMITED, FINE]).await;
    let aurora = Aurora::new(&addr, Secret::new("aur_x".into()));
    let body = aurora.ok("GET", "/anything", None, None).await.expect("ok");
    assert_eq!(body["a"], 1);
}

#[tokio::test]
async fn a_long_retry_after_is_passed_on_instead_of_waiting() {
    let addr = fake(vec![
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nConnection: close\r\n\
         Content-Length: 2\r\n\r\n{}",
    ])
    .await;
    let aurora = Aurora::new(&addr, Secret::new("aur_x".into()));
    match aurora.call("GET", "/anything", None, None).await {
        Err(Fail::Retry { retry_after, .. }) => assert_eq!(retry_after, Some(60)),
        _ => panic!("expected a retry"),
    }
}

#[tokio::test]
async fn a_server_error_and_a_missing_server_are_retryable() {
    let addr = fake(vec![
        "HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}",
    ])
    .await;
    let aurora = Aurora::new(&addr, Secret::new("aur_x".into()));
    assert!(matches!(
        aurora.call("GET", "/x", None, None).await,
        Err(Fail::Retry { .. })
    ));
    // Nothing listens on a port that was just released.
    let free = {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        listener.local_addr().expect("addr").to_string()
    };
    let gone = Aurora::new(&free, Secret::new("aur_x".into()));
    assert!(matches!(
        gone.call("GET", "/x", None, None).await,
        Err(Fail::Retry { .. })
    ));
}
