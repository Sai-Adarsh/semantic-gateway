#![cfg(unix)]

use axum::{Json, Router, body::Body, http::StatusCode, response::IntoResponse, routing::post};
use serde_json::{Value, json};
use std::{
    net::TcpListener as StdListener,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::Notify,
    time::{sleep, timeout},
};

const KEY: &str = "gateway-fixture-key";
const BIN: &str = env!("CARGO_BIN_EXE_semantic-gateway");

struct Gateway {
    child: Child,
    base: String,
    client: reqwest::Client,
}

impl Gateway {
    async fn start(config: &[(&str, &str)], demo: bool) -> Self {
        let reservation = StdListener::bind("127.0.0.1:0").unwrap();
        let addr = reservation.local_addr().unwrap().to_string();
        drop(reservation);
        let mut command = Command::new(BIN);
        command
            .envs(config.iter().copied())
            .env("LISTEN", &addr)
            .stderr(Stdio::inherit());
        if demo {
            command.arg("--demo");
        }
        let gateway = Self {
            child: command.spawn().unwrap(),
            base: format!("http://{addr}"),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
        };
        timeout(Duration::from_secs(5), async {
            loop {
                if gateway
                    .client
                    .get(format!("{}/healthz", gateway.base))
                    .send()
                    .await
                    .is_ok_and(|response| response.status() == StatusCode::OK)
                {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("gateway failed to start");
        gateway
    }

    async fn generate(&self, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}/generate", self.base))
            .bearer_auth(KEY)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn metrics(&self) -> String {
        self.client
            .get(format!("{}/metrics", self.base))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-INT", &self.child.id().to_string()])
            .status();
        for _ in 0..100 {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn demo_caches_equivalent_prompts_and_bypasses_explicitly_uncacheable_requests() {
    let gateway = Gateway::start(&[("CACHE_CAPACITY", "1")], true).await;
    let prompts = [
        ("Summarize the project status.", true, false),
        ("Give me a summary of the project status.", true, true),
        ("Summarize the project status.", false, false),
        ("How does cell division work?", true, false),
        ("Summarize the project status.", true, false),
        ("!!!", true, false),
    ];
    for (prompt, cacheable, hit) in prompts {
        let result: Value = gateway
            .generate(json!({"prompt":prompt, "cacheable":cacheable}))
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["cache_hit"], hit, "{prompt}");
        assert_eq!(result["coalesced"], false);
    }
    assert!(
        gateway
            .metrics()
            .await
            .contains("semantic_generation_calls_total 5")
    );
    assert_eq!(
        gateway.generate(json!({"prompt":" "})).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        gateway
            .generate(json!({"prompt":"x".repeat(8193)}))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn exact_only_skips_embeddings_and_never_reuses_a_semantic_match() {
    let embeds = Arc::new(AtomicUsize::new(0));
    let generations = Arc::new(AtomicUsize::new(0));
    let embed_count = embeds.clone();
    let generation_count = generations.clone();
    let upstream = Router::new()
        .route(
            "/embed",
            post(move || {
                let count = embed_count.clone();
                async move {
                    count.fetch_add(1, Ordering::Relaxed);
                    Json(json!({"data":[{"embedding":[1.0,0.0]}]}))
                }
            }),
        )
        .route(
            "/generate",
            post(move |Json(body): Json<Value>| {
                let count = generation_count.clone();
                async move {
                    count.fetch_add(1, Ordering::Relaxed);
                    let prompt = body["messages"][0]["content"].as_str().unwrap();
                    Json(
                        json!({"choices":[{"message":{"content":format!("answer for {prompt}")}}]}),
                    )
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let gateway = Gateway::start(
        &[
            ("GATEWAY_API_KEY", KEY),
            ("EMBEDDING_URL", &format!("http://{addr}/embed")),
            ("GENERATION_URL", &format!("http://{addr}/generate")),
            ("EMBEDDING_MODEL", "fixture"),
            ("GENERATION_MODEL", "fixture"),
        ],
        false,
    )
    .await;
    let cases = [
        ("private query", true, false, "private query", 0, 1),
        ("private query", true, true, "private query", 0, 1),
        ("semantic source", false, false, "semantic source", 1, 2),
        ("same vector", false, true, "semantic source", 2, 2),
        ("same vector", true, false, "same vector", 2, 3),
        ("same vector", false, true, "same vector", 2, 3),
    ];
    for (prompt, exact_only, cache_hit, expected, embedding_calls, generation_calls) in cases {
        let result: Value = gateway
            .generate(json!({"prompt":prompt,"exact_only":exact_only}))
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["answer"], format!("answer for {expected}"));
        assert_eq!(result["cache_hit"], cache_hit);
        assert_eq!(embeds.load(Ordering::Relaxed), embedding_calls);
        assert_eq!(generations.load(Ordering::Relaxed), generation_calls);
    }
    upstream.abort();
}

#[tokio::test]
async fn exact_duplicates_share_upstream_work_and_both_admission_limits_apply() {
    let upstream_calls = Arc::new(AtomicUsize::new(0));
    let generation_entered = Arc::new(Notify::new());
    let release_generation = Arc::new(Notify::new());
    let embed_calls = upstream_calls.clone();
    let generation_calls = upstream_calls.clone();
    let entered = generation_entered.clone();
    let release = release_generation.clone();
    let server = Router::new()
        .route(
            "/embed",
            post(move |Json(body): Json<Value>| {
                let calls = embed_calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    let vector = if body["input"] == "illegal embedding" {
                        vec![0.0, 0.0]
                    } else {
                        vec![1.0, 0.0]
                    };
                    Json(json!({"data": [{"embedding": vector}]}))
                }
            }),
        )
        .route(
            "/generate",
            post(move |Json(body): Json<Value>| {
                let calls = generation_calls.clone();
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    match body["messages"][0]["content"].as_str().unwrap() {
                        "burst" => {
                            entered.notify_one();
                            release.notified().await;
                            Json(json!({"choices":[{"message":{"content":"shared answer"}}]}))
                        }
                        "empty provider result" => Json(json!({"choices":[]})),
                        _ => Json(json!({"choices":[{"message":{"content":"x".repeat(65_537)}}]})),
                    }
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let embed_url = format!("http://{}/embed", listener.local_addr().unwrap());
    let generate_url = format!("http://{}/generate", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let gateway = Arc::new(
        Gateway::start(
            &[
                ("GATEWAY_API_KEY", KEY),
                ("EMBEDDING_URL", &embed_url),
                ("GENERATION_URL", &generate_url),
                ("EMBEDDING_MODEL", "fixture"),
                ("GENERATION_MODEL", "fixture"),
                ("GENERATION_API_KEY", "test"),
                ("CACHE_MAX_INFLIGHT", "1"),
                ("CACHE_MAX_WAITERS_PER_KEY", "1"),
            ],
            false,
        )
        .await,
    );
    let unauthorized = gateway
        .client
        .post(format!("{}/generate", gateway.base))
        .json(&json!({"prompt":"unauthorized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        gateway
            .client
            .get(format!("{}/metrics", gateway.base))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let origin = gateway.clone();
    let leader = tokio::spawn(async move { origin.generate(json!({"prompt":"burst"})).await });
    timeout(Duration::from_secs(5), generation_entered.notified())
        .await
        .unwrap();
    // The semantic flight occupies the only slot; an exact-only
    // caller must not inherit the semantic result.
    assert_eq!(
        gateway
            .generate(json!({"prompt":"burst", "exact_only":true}))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let bypass = gateway.generate(json!({"prompt":"bypass", "cacheable":false})).await;
    assert_eq!(bypass.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(bypass.headers()["retry-after"], "1");
    let joiner = gateway.clone();
    let follower = tokio::spawn(async move { joiner.generate(json!({"prompt":"burst"})).await });
    timeout(Duration::from_secs(2), async {
        while !gateway
            .metrics()
            .await
            .contains("semantic_coalesced_requests_total 1")
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    for prompt in ["burst", "separate"] {
        let response = gateway.generate(json!({"prompt":prompt})).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "1");
    }
    leader.abort();
    release_generation.notify_one();
    let response = follower
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(response["answer"], "shared answer");
    assert_eq!(response["coalesced"], true);
    assert_eq!(upstream_calls.load(Ordering::Relaxed), 2);
    let semantic = gateway
        .generate(json!({"prompt":"paraphrase"}))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(semantic["cache_hit"], true);
    assert_eq!(semantic["coalesced"], false);
    for prompt in ["empty provider result", "too big"] {
        assert_eq!(
            gateway
                .generate(json!({"prompt": prompt, "cacheable": false}))
                .await
                .status(),
            StatusCode::BAD_GATEWAY
        );
    }
    assert_eq!(
        gateway
            .generate(json!({"prompt":"illegal embedding"}))
            .await
            .status(),
        StatusCode::BAD_GATEWAY
    );
    assert!(gateway.metrics().await.contains("semantic_inflight_keys 0"));
    server.abort();
}

#[tokio::test]
async fn uncached_requests_share_the_upstream_limit_without_blocking_exact_hits() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let server = Router::new().route("/generate", post({
        let entered = entered.clone();
        let release = release.clone();
        move |Json(body): Json<Value>| {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                if body["messages"][0]["content"] == "blocked" {
                    entered.notify_one();
                    release.notified().await;
                    return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
                }
                (StatusCode::OK, Json(json!({"choices":[{"message":{"content":"answer"}}]})))
            }
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/generate", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let gateway = Arc::new(Gateway::start(
        &[
            ("GATEWAY_API_KEY", KEY),
            ("EMBEDDING_URL", &url),
            ("GENERATION_URL", &url),
            ("EMBEDDING_MODEL", "fixture"),
            ("GENERATION_MODEL", "fixture"),
            ("CACHE_MAX_INFLIGHT", "1"),
        ],
        false,
    ).await);
    let warm = json!({"prompt":"warm", "exact_only":true});
    assert_eq!(gateway.generate(warm.clone()).await.status(), StatusCode::OK);
    let origin = gateway.clone();
    let active = tokio::spawn(async move {
        origin.generate(json!({"prompt":"blocked", "cacheable":false})).await
    });
    timeout(Duration::from_secs(5), entered.notified()).await.unwrap();

    let hit = gateway.generate(warm).await.error_for_status().unwrap().json::<Value>().await.unwrap();
    assert_eq!(hit["cache_hit"], true);
    for request in [
        json!({"prompt":"new", "exact_only":true}),
        json!({"prompt":"other", "cacheable":false}),
    ] {
        let response = gateway.generate(request).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "1");
    }
    let metrics = gateway.metrics().await;
    assert!(metrics.contains("semantic_generation_calls_total 2\n"));
    assert!(metrics.contains("semantic_overload_rejected_total 2\n"));
    assert!(metrics.contains("semantic_inflight_keys 0\n"));
    assert!(metrics.contains("semantic_inflight_loads 1\n"));
    release.notify_one();
    assert_eq!(active.await.unwrap().status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        gateway.generate(json!({"prompt":"new", "exact_only":true})).await.status(),
        StatusCode::OK
    );
    assert!(gateway.metrics().await.contains("semantic_inflight_loads 0\n"));
    server.abort();
}

#[test]
fn rejects_out_of_range_gateway_settings_before_listening() {
    for (setting, value, reason) in [
        ("CACHE_CAPACITY", "0", "invalid cache capacity"),
        ("CACHE_TTL_SECONDS", "86401", "invalid cache capacity"),
        ("CACHE_SIMILARITY", "1.0", "invalid cache capacity"),
        ("CACHE_MAX_INFLIGHT", "0", "CACHE_MAX_INFLIGHT must"),
        ("CACHE_MAX_WAITERS_PER_KEY", "0", "CACHE_MAX_INFLIGHT must"),
        ("GATEWAY_API_KEY", "short", "GATEWAY_API_KEY must"),
    ] {
        let mut command = Command::new(BIN);
        command.env(setting, value);
        if setting != "GATEWAY_API_KEY" {
            command.arg("--demo");
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
    }
    for (url, model, reason) in [
        ("ftp://localhost", "fixture", "without URL credentials"),
        (
            "http://user:pass@localhost",
            "fixture",
            "without URL credentials",
        ),
        ("http://localhost", " ", "cannot be empty"),
    ] {
        let output = Command::new(BIN)
            .env("GATEWAY_API_KEY", KEY)
            .env("EMBEDDING_URL", url)
            .env("EMBEDDING_MODEL", model)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
    }
    let output = Command::new(BIN).arg("--unknown").output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage:"));
}

#[tokio::test]
async fn rejects_oversized_upstream_json_and_recovers() {
    let server = Router::new()
        .route(
            "/embed",
            post(|| async {
                Json(json!({"data": [{"embedding": [1.0, 0.0]}], "extra": "x".repeat(1024 * 1024)}))
            }),
        )
        .route(
            "/generate",
            post(|Json(body): Json<Value>| async move {
                let extra = if body["messages"][0]["content"] == "oversized completion" {
                    "x".repeat(1024 * 1024)
                } else {
                    String::new()
                };
                Json(json!({"choices": [{"message": {"content": "valid answer"}}], "extra": extra}))
                    .into_response()
                    .map(|body| Body::from_stream(body.into_data_stream()))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let gateway = Gateway::start(
        &[
            ("GATEWAY_API_KEY", KEY),
            ("EMBEDDING_URL", &format!("http://{addr}/embed")),
            ("GENERATION_URL", &format!("http://{addr}/generate")),
            ("EMBEDDING_MODEL", "fixture"),
            ("GENERATION_MODEL", "fixture"),
        ],
        false,
    )
    .await;
    let mut statuses = Vec::new();
    for body in [
        json!({"prompt": "oversized embedding"}),
        json!({"prompt": "oversized completion", "cacheable": false}),
    ] {
        statuses.push(gateway.generate(body).await.status());
    }
    assert_eq!(statuses, [StatusCode::BAD_GATEWAY; 2]);
    let reply = gateway
        .generate(json!({"prompt": "ordinary completion", "exact_only": true}))
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(reply["answer"], "valid answer");
    server.abort();
}

#[tokio::test]
async fn accepts_escaped_json_for_an_in_limit_utf8_prompt() {
    let gateway = Gateway::start(&[], true).await;
    let prompt = "é".repeat(4096);
    let body = format!(
        r#"{{"prompt":"{}","cacheable":false}}"#,
        r"\u00e9".repeat(4096),
    );
    let response = gateway
        .client
        .post(format!("{}/generate", gateway.base))
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let completion: Value = response.json().await.unwrap();
    assert_eq!(completion["answer"], format!("Fixture response for: {prompt}"));
}

#[tokio::test]
async fn does_not_cache_completion_bodies_from_upstream_redirects() {
    let calls = Arc::new(AtomicUsize::new(0));
    let upstream = Router::new().route("/generate", post({
        let calls = calls.clone();
        move || {
            let calls = calls.clone();
            async move {
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    return (
                        StatusCode::TEMPORARY_REDIRECT,
                        [("Location", "/replacement")],
                        Json(json!({"choices":[{"message":{"content":"redirect body"}}]})),
                    ).into_response();
                }
                Json(json!({"choices":[{"message":{"content":"fresh answer"}}]})).into_response()
            }
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}/generate", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let gateway = Gateway::start(&[
        ("GATEWAY_API_KEY", KEY),
        ("EMBEDDING_URL", &upstream_url),
        ("GENERATION_URL", &upstream_url),
        ("EMBEDDING_MODEL", "fixture"),
        ("GENERATION_MODEL", "fixture"),
    ], false).await;

    let request = json!({"prompt":"same prompt", "exact_only":true});
    let response = gateway.generate(request.clone()).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    for expected_hit in [false, true] {
        let response = gateway.generate(request.clone()).await.error_for_status().unwrap();
        let completion: Value = response.json().await.unwrap();
        assert_eq!(completion["answer"], "fresh answer");
        assert_eq!(completion["cache_hit"], expected_hit);
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    upstream.abort();
}

#[tokio::test]
async fn rejects_embedding_results_that_do_not_match_the_single_input() {
    let generation_calls = Arc::new(AtomicUsize::new(0));
    let upstream = Router::new()
        .route("/embed", post(|Json(body): Json<Value>| async move {
            let data = match body["input"].as_str().unwrap() {
                "wrong index" => json!([{"index": 1, "embedding": [1.0, 0.0]}]),
                "too many" => json!([
                    {"index": 0, "embedding": [1.0, 0.0]},
                    {"index": 1, "embedding": [0.0, 1.0]},
                ]),
                _ => json!([{"index": 0, "embedding": [1.0, 0.0]}]),
            };
            Json(json!({"data": data}))
        }))
        .route("/generate", post({
            let calls = generation_calls.clone();
            move || async move {
                calls.fetch_add(1, Ordering::Relaxed);
                Json(json!({"choices": [{"message": {"content": "expected answer"}}]}))
            }
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}", listener.local_addr().unwrap());
    let embed_url = format!("{upstream_url}/embed");
    let generate_url = format!("{upstream_url}/generate");
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let gateway = Gateway::start(&[
        ("GATEWAY_API_KEY", KEY),
        ("EMBEDDING_URL", &embed_url),
        ("GENERATION_URL", &generate_url),
        ("EMBEDDING_MODEL", "fixture"),
        ("GENERATION_MODEL", "fixture"),
    ], false).await;

    for prompt in ["wrong index", "too many"] {
        let response = gateway.generate(json!({"prompt": prompt})).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{prompt}");
    }
    assert_eq!(generation_calls.load(Ordering::Relaxed), 0);
    for (prompt, hit) in [("valid prompt", false), ("same meaning", true)] {
        let response = gateway.generate(json!({"prompt": prompt})).await.error_for_status().unwrap();
        let result: Value = response.json().await.unwrap();
        assert_eq!(result["answer"], "expected answer");
        assert_eq!(result["cache_hit"], hit);
    }
    assert_eq!(generation_calls.load(Ordering::Relaxed), 1);
    upstream.abort();
}
