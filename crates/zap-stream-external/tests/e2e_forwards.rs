mod common;

use common::api_client::ApiClient;
use common::config::TestConfig;
use common::db::TestDb;
use common::docker;
use common::ffmpeg::FfmpegStream;
use nostr_sdk::{Keys, ToBech32};
use std::time::Duration;

/// Wait up to `timeout_secs` for `marker` to appear in the container logs since `since`.
async fn wait_for_log(container: &str, since: &str, marker: &str, timeout_secs: u64) -> bool {
    for _ in 0..timeout_secs / 5 {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if docker::get_docker_logs_since(container, since)
            .await
            .contains(marker)
        {
            return true;
        }
    }
    false
}

fn now_rfc3339() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// A forward reaches its target whichever of the user's keys goes live:
/// a custom key first, then the primary key, as core's forwarder egress does.
///
/// The forward target is a second test user's Cloudflare ingest, so the
/// forward is seen arriving as that user's input going live.
#[tokio::test]
#[ignore]
async fn e2e_forward_from_custom_and_primary_keys() {
    let config = TestConfig::from_env();
    let total_steps = 7;

    // ── Step 1: Prerequisites ──────────────────────────────────────────
    println!("[TEST] Step 1/{total_steps}: Check prerequisites");
    assert!(
        docker::check_docker_available().await,
        "Docker is not running"
    );
    assert!(
        docker::command_exists("ffmpeg").await,
        "ffmpeg not found on PATH"
    );
    let ext_container = docker::detect_container("zap-stream-external")
        .await
        .or(config.external_container.clone())
        .expect("Cannot find zap-stream-external container");
    let db = TestDb::connect(&config.db_connection_string()).await;
    println!("[PASS] Step 1/{total_steps}: Check prerequisites");

    // ── Step 2: Streamer and sink accounts ─────────────────────────────
    println!("[TEST] Step 2/{total_steps}: Create streamer and sink accounts");
    let rtmps_of = |account: &serde_json::Value| {
        let rtmps = account["endpoints"]
            .as_array()
            .expect("no endpoints")
            .iter()
            .find(|e| e["name"].as_str().unwrap_or("").starts_with("RTMPS-"))
            .expect("No RTMPS endpoint")
            .clone();
        (
            rtmps["url"].as_str().unwrap().to_string(),
            rtmps["key"].as_str().unwrap().to_string(),
        )
    };

    let streamer_nsec = Keys::generate()
        .secret_key()
        .to_bech32()
        .expect("bech32 nsec");
    let streamer = ApiClient::new(&streamer_nsec, &config.api_base_url()).await;
    db.ensure_user_exists(&streamer.pubkey_hex()).await;
    let (rtmp_url, primary_key) = rtmps_of(&streamer.get_account().await);

    let sink_nsec = Keys::generate()
        .secret_key()
        .to_bech32()
        .expect("bech32 nsec");
    let sink = ApiClient::new(&sink_nsec, &config.api_base_url()).await;
    db.ensure_user_exists(&sink.pubkey_hex()).await;
    let (sink_url, sink_key) = rtmps_of(&sink.get_account().await);
    let sink_input = db
        .get_external_id(&sink.pubkey_hex())
        .await
        .expect("No external_id for sink user");
    let sink_marker = format!("live_input.connected for input_id: {}", sink_input);
    println!(
        "[PASS] Step 2/{total_steps}: Sink input {}",
        &sink_input[..8]
    );

    // ── Step 3: Add a forward to the sink, then create a custom key ────
    println!("[TEST] Step 3/{total_steps}: Add forward, then create custom key");
    let sink_target = format!("{}{}", sink_url, sink_key);
    let fwd = streamer.create_forward("sink", &sink_target).await;
    assert!(fwd["id"].as_u64().is_some(), "No forward id: {fwd}");

    let key_resp = streamer
        .create_key("Forward test", "Forward test", &["forward-test"])
        .await;
    let custom_key = key_resp["key"].as_str().expect("No 'key'").to_string();
    let keys = streamer.list_keys().await;
    let stream_id = keys
        .as_array()
        .expect("keys list is not an array")
        .iter()
        .find(|k| k["key"].as_str() == Some(&custom_key))
        .and_then(|k| k["stream_id"].as_str())
        .expect("Custom key missing stream_id")
        .to_string();
    let custom_input = db
        .get_custom_key_external_id(&stream_id)
        .await
        .expect("No external_id for custom key");
    println!(
        "[PASS] Step 3/{total_steps}: Forward {} added, custom key input {}",
        fwd["id"],
        &custom_input[..8]
    );

    // ── Step 4: Stream to the custom key, sink goes live ───────────────
    println!("[TEST] Step 4/{total_steps}: Stream to custom key, expect forward to sink");
    let start = now_rfc3339();
    let mut ffmpeg = FfmpegStream::start_rtmps(&rtmp_url, &custom_key, 120, 1000).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(ffmpeg.is_running(), "FFmpeg died immediately (custom key)");
    let custom_marker = format!("live_input.connected for input_id: {}", custom_input);
    assert!(
        wait_for_log(&ext_container, &start, &custom_marker, 60).await,
        "Custom key input never connected: '{custom_marker}'"
    );
    assert!(
        wait_for_log(&ext_container, &start, &sink_marker, 60).await,
        "Forward never reached the sink from the custom key: '{sink_marker}'"
    );
    println!("[PASS] Step 4/{total_steps}: Sink went live from the custom key");

    // ── Step 5: Cloudflare shows the output on the custom key input ────
    println!("[TEST] Step 5/{total_steps}: Cloudflare output on custom key input");
    if let (Some(cf_token), Some(cf_account)) =
        (&config.cloudflare_api_token, &config.cloudflare_account_id)
    {
        let cf_url = format!(
            "https://api.cloudflare.com/client/v4/accounts/{}/stream/live_inputs/{}/outputs",
            cf_account, custom_input
        );
        let cf_resp: serde_json::Value = reqwest::Client::new()
            .get(&cf_url)
            .header("Authorization", format!("Bearer {}", cf_token))
            .send()
            .await
            .expect("CF API call failed")
            .json()
            .await
            .expect("CF API invalid JSON");
        let outputs = cf_resp["result"].as_array().expect("No outputs array");
        assert_eq!(outputs.len(), 1, "Expected one output: {cf_resp}");
        assert_eq!(outputs[0]["streamKey"].as_str(), Some(sink_key.as_str()));
        assert_eq!(outputs[0]["enabled"].as_bool(), Some(true));
        println!("[PASS] Step 5/{total_steps}: One enabled output to the sink");
    } else {
        println!("[PASS] Step 5/{total_steps}: Cloudflare API check skipped (no credentials)");
    }

    ffmpeg.stop().await;
    tokio::time::sleep(Duration::from_secs(20)).await;

    // ── Step 6: Stream to the primary key, sink goes live again ────────
    println!("[TEST] Step 6/{total_steps}: Stream to primary key, expect forward to sink");
    let start = now_rfc3339();
    let mut ffmpeg = FfmpegStream::start_rtmps(&rtmp_url, &primary_key, 120, 1000).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(ffmpeg.is_running(), "FFmpeg died immediately (primary key)");
    assert!(
        wait_for_log(&ext_container, &start, &sink_marker, 60).await,
        "Forward never reached the sink from the primary key: '{sink_marker}'"
    );
    println!("[PASS] Step 6/{total_steps}: Sink went live from the primary key");

    // ── Step 7: Stop ───────────────────────────────────────────────────
    println!("[TEST] Step 7/{total_steps}: Stop stream");
    ffmpeg.stop().await;
    tokio::time::sleep(Duration::from_secs(15)).await;
    println!("[PASS] Step 7/{total_steps}: Stream stopped");

    println!("\n====== ALL {total_steps}/{total_steps} STEPS PASSED ======");
}
