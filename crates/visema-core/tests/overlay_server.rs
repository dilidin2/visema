//! Integration test for the overlay HTTP/WS server: a real WebSocket client
//! connects to the axum endpoint, receives a broadcast, and sends an ack
//! back to the queue's ack signal.

use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use visema_core::overlay::{router, WsManager};
use visema_core::queue::AckSignal;

#[tokio::test]
async fn ws_client_receives_broadcast_and_sends_ack() {
    let audio_ack = AckSignal::new();
    let gif_ack = AckSignal::new();
    let manager = Arc::new(WsManager::new(audio_ack.clone(), gif_ack.clone()));

    let sounds_dir = std::env::temp_dir();
    let app = router(Arc::clone(&manager), sounds_dir, "center".into(), 40);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Connect a WebSocket client to /ws.
    let (ws, _resp) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
        .await
        .unwrap();
    let (mut ws_tx, mut ws_rx) = ws.split();

    // Give the server a moment to register the connection.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(manager.connection_count(), 1);

    // The queue's broadcast path reaches the client.
    manager
        .broadcast(&serde_json::json!({
            "type": "gif",
            "url": "https://i.giphy.com/media/x.gif",
            "duration": 8,
            "user": "viewer"
        }))
        .await;
    let msg = ws_rx.next().await.unwrap().unwrap();
    let v: serde_json::Value = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
    assert_eq!(v["type"], "gif");
    assert_eq!(v["url"], "https://i.giphy.com/media/x.gif");

    // The client's ack reaches the queue's ack signal.
    let baseline = audio_ack.arm();
    ws_tx
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({ "ack": "audio_done" }).to_string(),
        ))
        .await
        .unwrap();
    assert!(
        audio_ack
            .wait_since(baseline, std::time::Duration::from_secs(2))
            .await
    );
}
