use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use switchbot_exporter::{
    config::{Config, Values},
    server,
    switchbot::{Device, Switchbot, signature},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
    task::JoinHandle,
};
use tower::ServiceExt;

#[derive(Clone)]
struct MockResponse {
    status: StatusCode,
    retry_after: Option<String>,
    body: String,
}

impl MockResponse {
    fn json(value: Value) -> Self {
        Self {
            retry_after: None,
            status: StatusCode::OK,
            body: value.to_string(),
        }
    }
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: Method,
    path: String,
    headers: HeaderMap,
}

struct MockState {
    responses: Mutex<HashMap<String, VecDeque<MockResponse>>>,
    requests: Mutex<Vec<RecordedRequest>>,
    changed: Notify,
    stalled: AtomicBool,
    stalled_path: Mutex<Option<String>>,
}

struct MockApi {
    state: Arc<MockState>,
    url: reqwest::Url,
    server: JoinHandle<()>,
}

impl MockApi {
    async fn new(responses: Vec<(String, Vec<MockResponse>)>) -> Self {
        let state = Arc::new(MockState {
            responses: Mutex::new(
                responses
                    .into_iter()
                    .map(|(path, values)| (path, values.into()))
                    .collect(),
            ),
            requests: Mutex::new(Vec::new()),
            changed: Notify::new(),
            stalled: AtomicBool::new(false),
            stalled_path: Mutex::new(None),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url =
            reqwest::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let app = Router::new()
            .fallback(mock_response)
            .with_state(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { state, url, server }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.state.requests.lock().unwrap().clone()
    }

    async fn wait_for_requests(&self, count: usize) {
        loop {
            let changed = self.state.changed.notified();
            if self.state.requests.lock().unwrap().len() >= count {
                return;
            }
            changed.await;
        }
    }

    fn client(&self, values: &Values) -> Switchbot {
        Switchbot::from_values(values, self.url.clone()).unwrap()
    }
}

impl Drop for MockApi {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn mock_response(State(state): State<Arc<MockState>>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    state.requests.lock().unwrap().push(RecordedRequest {
        method: request.method().clone(),
        path: path.clone(),
        headers: request.headers().clone(),
    });
    state.changed.notify_one();
    let stalled_path = state.stalled_path.lock().unwrap().as_deref() == Some(path.as_str());
    if state.stalled.load(Ordering::Relaxed) || stalled_path {
        std::future::pending::<()>().await;
    }
    let response = state
        .responses
        .lock()
        .unwrap()
        .get_mut(&path)
        .and_then(|queue| {
            if queue.len() > 1 {
                queue.pop_front()
            } else {
                queue.front().cloned()
            }
        })
        .unwrap_or(MockResponse {
            retry_after: None,
            status: StatusCode::NOT_FOUND,
            body: "unexpected mock request".to_owned(),
        });
    let mut result = (
        response.status,
        [("content-type", "application/json")],
        response.body,
    )
        .into_response();
    if let Some(header) = response.retry_after {
        result
            .headers_mut()
            .insert("retry-after", header.parse().unwrap());
    }
    result
}

fn configuration() -> Values {
    Values::from([
        (
            "SWITCHBOT_API_TOKEN".to_owned(),
            "mock-token-not-a-real-credential".to_owned(),
        ),
        (
            "SWITCHBOT_API_SECRET".to_owned(),
            "mock-secret-not-a-real-credential".to_owned(),
        ),
        ("DELAY_SECOND".to_owned(), "0".to_owned()),
    ])
}

fn devices_response(devices: Value) -> MockResponse {
    MockResponse::json(json!({"statusCode": 100, "body": {"deviceList": devices}}))
}

fn meter_devices() -> MockResponse {
    devices_response(json!([{"deviceId": "meter", "deviceType": "Meter", "deviceName": "居間"}]))
}

fn status_response(body: Value) -> MockResponse {
    MockResponse::json(json!({"statusCode": 100, "body": body}))
}

fn device_status_errors(values: &Values) -> Vec<(&'static str, MockResponse)> {
    let private_details = format!(
        "raw-upstream-detail: {} {}",
        values["SWITCHBOT_API_TOKEN"], values["SWITCHBOT_API_SECRET"]
    );
    vec![
        (
            "http-503",
            MockResponse {
                retry_after: None,
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: private_details.clone(),
            },
        ),
        (
            "api-190",
            MockResponse::json(json!({
                "statusCode": 190,
                "body": {"battery": 1},
                "message": private_details,
            })),
        ),
        (
            "invalid-json",
            MockResponse {
                retry_after: None,
                status: StatusCode::OK,
                body: format!("{{broken-json {private_details}"),
            },
        ),
        (
            "missing-body",
            MockResponse::json(json!({"statusCode": 100, "message": private_details})),
        ),
        ("null-body", status_response(Value::Null)),
        (
            "invalid-metric",
            status_response(json!({"battery": 1, "humidity": private_details})),
        ),
    ]
}

fn assert_scrape_counts(body: &str, successful: usize, failed: usize) {
    let counts: Vec<_> = body
        .lines()
        .filter(|line| !line.starts_with('#') && !line.starts_with("switchbot_device_"))
        .collect();
    assert_eq!(
        counts,
        [
            format!("switchbot_scrape_devices_target {}", successful + failed),
            format!("switchbot_scrape_devices_successful {successful}"),
            format!("switchbot_scrape_devices_failed {failed}"),
        ]
    );
    assert_eq!(body.matches("# HELP switchbot_scrape_devices_").count(), 3);
    assert_eq!(body.matches("# TYPE switchbot_scrape_devices_").count(), 3);
}

fn assert_no_device_samples(body: &str) {
    assert_eq!(body.lines().count(), 23);
    assert_eq!(body.matches("# HELP ").count(), 10);
    assert_eq!(body.matches("# TYPE ").count(), 10);
    assert!(!body.contains("device_id="));
}

fn assert_no_upstream_details(body: &str, values: &Values) {
    assert!(!body.contains(&values["SWITCHBOT_API_TOKEN"]));
    assert!(!body.contains(&values["SWITCHBOT_API_SECRET"]));
    assert!(!body.contains("raw-upstream-detail"));
    assert!(!body.contains("broken-json"));
}

fn request(method: Method, path: &str) -> Request {
    Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap()
}

async fn response_text(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

// 仮想時刻の自動進行を止め、ネットワーク I/O と明示的な advance を分離する。
// 実時間の計測や性能比較は行わない。
struct ControlledClock(JoinHandle<()>);

impl ControlledClock {
    fn new() -> Self {
        Self(tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        }))
    }
}

impl Drop for ControlledClock {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn fetch_list_after_delay(api: &MockApi, mut client: Switchbot, seconds: u64) -> Vec<Device> {
    let requests = api.requests().len();
    let next = tokio::spawn(async move { client.fetch_devices().await });
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(seconds - 1)).await;
    // 通信に必要な I/O を処理し、仮想時刻を進めず送信の有無を確かめる。
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert!(!next.is_finished());
    assert_eq!(api.requests().len(), requests);
    tokio::time::advance(Duration::from_secs(1)).await;
    next.await.unwrap().unwrap()
}

/// 固定の timestamp に対して既存 API の HMAC-SHA256 署名が生成されること。
/// Arrange: 固定の token・secret・ミリ秒 timestamp が用意されること。
/// Act: 署名が生成されること。
/// Assert: 空 nonce の既知ベクトルと一致すること。
#[test]
fn signature_matches_the_existing_empty_nonce_protocol() {
    // Arrange
    let (token, secret, timestamp) = ("token", "secret", "1700000000123");

    // Act
    let sign = signature(token, secret, timestamp);

    // Assert
    assert_eq!(sign, "b8vjmGGymLPqhpJCvYILnsZKooc81rsyjzi2kE+Nxw8=");
}

/// HTTP 境界へ GET と正しい認証ヘッダーが送信されること。
/// Arrange: 空の一覧を返すローカル API が用意されること。
/// Act: デバイス一覧が取得されること。
/// Assert: token・ミリ秒 timestamp・空 nonce・対応する署名が送信されること。
#[tokio::test]
async fn api_requests_use_exact_authentication_headers() {
    // Arrange
    let values = configuration();
    let api = MockApi::new(vec![(
        "/v1.1/devices".to_owned(),
        vec![devices_response(json!([]))],
    )])
    .await;
    let mut client = api.client(&values);

    // Act
    let devices = client.fetch_devices().await.unwrap();

    // Assert
    assert!(devices.is_empty());
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    let sent = &requests[0];
    assert_eq!(sent.method, Method::GET);
    assert_eq!(sent.path, "/v1.1/devices");
    assert_eq!(sent.headers["authorization"], values["SWITCHBOT_API_TOKEN"]);
    assert_eq!(sent.headers["nonce"], "");
    let timestamp = sent.headers["t"].to_str().unwrap();
    assert!(timestamp.len() >= 13);
    assert!(timestamp.parse::<u128>().is_ok());
    let mut hmac =
        Hmac::<Sha256>::new_from_slice(values["SWITCHBOT_API_SECRET"].as_bytes()).unwrap();
    hmac.update(format!("{}{timestamp}", values["SWITCHBOT_API_TOKEN"]).as_bytes());
    assert_eq!(
        sent.headers["sign"],
        STANDARD.encode(hmac.finalize().into_bytes())
    );
}

/// deviceType がないデバイスも一覧の順序を保って取得されること。
/// Arrange: 通常デバイス・種類欠落・未知の種類を含む一覧が用意されること。
/// Act: デバイス一覧が取得されること。
/// Assert: 名前・識別子と種類の既定値が保持されること。
#[tokio::test]
async fn device_list_preserves_order_unknown_types_and_missing_type_default() {
    // Arrange
    let api = MockApi::new(vec![(
        "/v1.1/devices".to_owned(),
        vec![devices_response(json!([
            {"deviceId": "first", "deviceType": "Meter", "deviceName": "温度計"},
            {"deviceId": "missing", "deviceName": "種類なし"},
            {"deviceId": "unknown", "deviceType": "Future Device", "deviceName": "未知"}
        ]))],
    )])
    .await;
    let mut client = api.client(&configuration());

    // Act
    let devices = client.fetch_devices().await.unwrap();

    // Assert
    assert_eq!(
        devices,
        [
            Device {
                device_id: "first".to_owned(),
                device_type: "Meter".to_owned(),
                device_name: "温度計".to_owned()
            },
            Device {
                device_id: "missing".to_owned(),
                device_type: "-".to_owned(),
                device_name: "種類なし".to_owned()
            },
            Device {
                device_id: "unknown".to_owned(),
                device_type: "Future Device".to_owned(),
                device_name: "未知".to_owned()
            },
        ]
    );
}

/// 十二種類の対応デバイスだけが取得され、未知・欠落・赤外線一覧が除外されること。
/// Arrange: 全対応種類と対象外のデバイスが用意されること。
/// Act: 一覧からメトリクスが取得されること。
/// Assert: 対応種類の順序でのみ status API が呼び出されること。
#[tokio::test]
async fn metrics_fetches_every_supported_device_and_skips_unsupported_lists() {
    // Arrange
    let supported = [
        "Bot",
        "Ceiling Light",
        "Color Bulb",
        "Contact Sensor",
        "Curtain",
        "Hub Mini",
        "Indoor Cam",
        "Meter",
        "MeterPro(CO2)",
        "Motion Sensor",
        "Plug Mini (JP)",
        "Remote",
    ];
    let mut devices: Vec<_> = supported.iter().enumerate().map(|(index, kind)| {
        json!({"deviceId": format!("supported-{index}"), "deviceType": kind, "deviceName": kind})
    }).collect();
    devices.extend([
        json!({"deviceId": "unknown", "deviceType": "TV", "deviceName": "未知"}),
        json!({"deviceId": "missing", "deviceName": "種類なし"}),
    ]);
    let list = MockResponse::json(json!({"body": {
        "deviceList": devices,
        "infraredRemoteList": [{"deviceId": "infrared", "deviceType": "Remote", "deviceName": "赤外線"}]
    }}));
    let mut responses = vec![("/v1.1/devices".to_owned(), vec![list])];
    for index in 0..supported.len() {
        responses.push((
            format!("/v1.1/devices/supported-{index}/status"),
            vec![status_response(json!({"battery": 80}))],
        ));
    }
    let api = MockApi::new(responses).await;
    let mut client = api.client(&configuration());

    // Act
    let metrics = client.fetch_metrics().await.unwrap().render();

    // Assert
    let paths: Vec<_> = api
        .requests()
        .into_iter()
        .map(|request| request.path)
        .collect();
    let expected: Vec<_> = std::iter::once("/v1.1/devices".to_owned())
        .chain((0..supported.len()).map(|index| format!("/v1.1/devices/supported-{index}/status")))
        .collect();
    assert_eq!(paths, expected);
    assert_scrape_counts(&metrics, 12, 0);
    assert_eq!(
        metrics
            .lines()
            .filter(|line| line.starts_with("switchbot_device_"))
            .count(),
        12
    );
    assert!(!metrics.contains("device_id=\"unknown\""));
    assert!(!metrics.contains("device_id=\"missing\""));
    assert!(!metrics.contains("device_id=\"infrared\""));
}

/// device ID が一つの path segment として送信され、status 全体が保持されること。
/// Arrange: path の予約文字を含む ID と追加フィールドを持つ応答が用意されること。
/// Act: 指定 ID の status が取得されること。
/// Assert: 別の URL へ変形せず完全な API 応答が返されること。
#[tokio::test]
async fn device_status_encodes_the_id_and_preserves_the_full_response() {
    // Arrange
    let expected =
        json!({"statusCode": 100, "body": {"battery": 88, "power": "on"}, "message": "success"});
    let path = "/v1.1/devices/device%2Fid%3Fx=1%20%23%22/status";
    let api = MockApi::new(vec![(
        path.to_owned(),
        vec![MockResponse::json(expected.clone())],
    )])
    .await;
    let mut client = api.client(&configuration());

    // Act
    let status = client
        .fetch_device_status("device/id?x=1 #\"")
        .await
        .unwrap();

    // Assert
    assert_eq!(status, expected);
    assert_eq!(api.requests()[0].path, path);
}

/// cache TTL の境界までは再取得されず、期限後に更新されること。
/// Arrange: 値が変化する API と 10 秒 TTL の cache が用意されること。
/// Act: 仮想時刻を TTL の境界と直後へ進めて取得されること。
/// Assert: 境界では旧値が返り、期限後だけ二回目の API が呼ばれること。
#[tokio::test(start_paused = true)]
async fn cache_reuses_values_through_ttl_and_refreshes_after_expiry() {
    // Arrange
    let _clock = ControlledClock::new();
    let mut values = configuration();
    values.insert("CACHE_EXPIRE_SECOND".to_owned(), "10".to_owned());
    let api = MockApi::new(vec![(
        "/v1.1/devices/meter/status".to_owned(),
        vec![
            status_response(json!({"battery": 80})),
            status_response(json!({"battery": 70})),
        ],
    )])
    .await;
    let mut client = api.client(&values);
    let initial = client.fetch_device_status("meter").await.unwrap();

    // Act
    tokio::time::advance(Duration::from_secs(10)).await;
    let boundary = client.fetch_device_status("meter").await.unwrap();
    let boundary_requests = api.requests().len();
    tokio::time::advance(Duration::from_millis(1)).await;
    let refreshed = client.fetch_device_status("meter").await.unwrap();

    // Assert
    assert_eq!(initial["body"]["battery"], 80);
    assert_eq!(boundary, initial);
    assert_eq!(boundary_requests, 1);
    assert_eq!(refreshed["body"]["battery"], 70);
    assert_eq!(api.requests().len(), 2);
}

/// 有効期間が 0 秒以下なら毎回 API が呼び出されること。
/// Arrange: 有効期間に 0 と負の秒数が指定されること。
/// Act: 同じ status が続けて二回取得されること。
/// Assert: どちらの設定でも二回の HTTP 呼び出しが行われること。
#[tokio::test]
async fn disabled_cache_never_reuses_a_response() {
    // Arrange
    for ttl in ["0", "-1"] {
        let mut values = configuration();
        values.insert("CACHE_EXPIRE_SECOND".to_owned(), ttl.to_owned());
        let api = MockApi::new(vec![(
            "/v1.1/devices/meter/status".to_owned(),
            vec![status_response(json!({"battery": 80}))],
        )])
        .await;
        let mut client = api.client(&values);

        // Act
        client.fetch_device_status("meter").await.unwrap();
        client.fetch_device_status("meter").await.unwrap();

        // Assert
        assert_eq!(api.requests().len(), 2, "CACHE_EXPIRE_SECOND={ttl}");
    }
}

/// 成否にかかわらず次の実リクエストだけが指定間隔まで待機させられること。
/// Arrange: 正常・HTTP エラー・API エラー・不正 JSON のいずれかと 5 秒の間隔が設定されること。
/// Act: 初回結果と正常時の cache が取得され、2 秒後に別の URL が要求されること。
/// Assert: cache は即座に返され、初回完了から 5 秒後にだけ次の API が呼ばれること。
#[tokio::test(start_paused = true)]
async fn request_delay_spaces_real_requests_after_success_and_failure() {
    // Arrange
    let _clock = ControlledClock::new();
    let mut values = configuration();
    values.insert("DELAY_SECOND".to_owned(), "5".to_owned());
    let mut cases = device_status_errors(&values);
    cases.retain(|(kind, _)| matches!(*kind, "http-503" | "api-190" | "invalid-json"));
    cases.push(("success", status_response(json!({"battery": 88}))));
    for (kind, first) in cases {
        let api = MockApi::new(vec![
            ("/v1.1/devices/meter/status".to_owned(), vec![first]),
            ("/v1.1/devices".to_owned(), vec![meter_devices()]),
        ])
        .await;
        let mut client = api.client(&values);

        // Act
        let result = client.fetch_device_status("meter").await;
        assert_eq!(result.is_ok(), kind == "success", "{kind}");
        if let Ok(first) = result {
            assert_eq!(client.fetch_device_status("meter").await.unwrap(), first);
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        let devices = fetch_list_after_delay(&api, client, 3).await;

        // Assert
        assert_eq!(devices[0].device_id, "meter", "{kind}");
        assert_eq!(api.requests().len(), 2, "{kind}");
    }
}

/// 通信 timeout になった時点から次の API までの間隔が確保されること。
/// Arrange: 一覧が応答せず 2 秒の timeout と 5 秒の間隔が設定されること。
/// Act: timeout 後に同じ一覧が再要求され、仮想時刻が進められること。
/// Assert: 通信開始から 7 秒後に初めて再取得されること。
#[tokio::test(start_paused = true)]
async fn request_delay_starts_when_the_timed_out_request_ends() {
    // Arrange
    let _clock = ControlledClock::new();
    let mut values = configuration();
    values.insert("API_TIMEOUT_SECOND".to_owned(), "2".to_owned());
    values.insert("DELAY_SECOND".to_owned(), "5".to_owned());
    let api = MockApi::new(vec![("/v1.1/devices".to_owned(), vec![meter_devices()])]).await;
    api.state.stalled.store(true, Ordering::Relaxed);
    let mut client = api.client(&values);
    let first = tokio::spawn(async move {
        assert!(client.fetch_devices().await.is_err());
        client
    });
    api.wait_for_requests(1).await;

    // Act
    tokio::time::advance(Duration::from_secs(2)).await;
    let client = first.await.unwrap();
    api.state.stalled.store(false, Ordering::Relaxed);
    let devices = fetch_list_after_delay(&api, client, 5).await;

    // Assert
    assert_eq!(devices[0].device_id, "meter");
    assert_eq!(api.requests().len(), 2);
}

/// 利用制限の方が短い場合も通常の最小間隔が適用されること。
/// Arrange: 5 秒の間隔と 2 秒の Retry-After が用意されること。
/// Act: 制限中と解除時に一覧が再要求されること。
/// Assert: 制限中は即座に失敗し、解除後は残りの 3 秒だけ待機させられること。
#[tokio::test(start_paused = true)]
async fn a_short_rate_limit_preserves_the_normal_request_interval() {
    // Arrange
    let _clock = ControlledClock::new();
    let mut values = configuration();
    values.insert("DELAY_SECOND".to_owned(), "5".to_owned());
    let limited = MockResponse {
        status: StatusCode::TOO_MANY_REQUESTS,
        retry_after: Some("2".to_owned()),
        body: String::new(),
    };
    let api = MockApi::new(vec![(
        "/v1.1/devices".to_owned(),
        vec![limited, meter_devices()],
    )])
    .await;
    let mut client = api.client(&values);

    // Act
    assert!(client.fetch_devices().await.is_err());
    let suppressed = client.fetch_devices().await;
    tokio::time::advance(Duration::from_secs(2)).await;
    let recovered = fetch_list_after_delay(&api, client, 3).await;

    // Assert
    assert!(suppressed.is_err());
    assert_eq!(recovered[0].device_id, "meter");
    assert_eq!(api.requests().len(), 2);
}

/// API 制限中は後続端末を含む正常 cache だけが再利用されること。
/// Arrange: 正常・429・未取得・cache 済みの順で四台の対象端末が用意されること。
/// Act: 制限の発生時・制限中・解除時に同じ endpoint が scrape されること。
/// Assert: 部分成功の集計と正常値が維持され、解除時に欠測した二台だけが取得されること。
#[tokio::test(start_paused = true)]
async fn rate_limited_scrapes_reuse_healthy_cache_and_recover_missing_devices() {
    // Arrange
    let _clock = ControlledClock::new();
    let values = configuration();
    let devices: Vec<_> = ["good", "limited", "skipped", "cached"]
        .map(|id| json!({"deviceId": id, "deviceType": "Meter", "deviceName": id}))
        .into();
    let api = MockApi::new(vec![
        (
            "/v1.1/devices".to_owned(),
            vec![devices_response(json!(devices))],
        ),
        (
            "/v1.1/devices/good/status".to_owned(),
            vec![status_response(json!({"battery": 88}))],
        ),
        (
            "/v1.1/devices/limited/status".to_owned(),
            vec![
                MockResponse {
                    status: StatusCode::TOO_MANY_REQUESTS,
                    retry_after: Some("12".to_owned()),
                    body: "raw-upstream-detail".to_owned(),
                },
                status_response(json!({"battery": 77})),
            ],
        ),
        (
            "/v1.1/devices/skipped/status".to_owned(),
            vec![status_response(json!({"battery": 66}))],
        ),
        (
            "/v1.1/devices/cached/status".to_owned(),
            vec![status_response(json!({"battery": 55}))],
        ),
    ])
    .await;
    let mut client = api.client(&values);
    client.fetch_device_status("cached").await.unwrap();
    let app = server::router(PathBuf::new(), Some(client));

    // Act
    for seconds in [0, 1, 10] {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        let partial = app
            .clone()
            .oneshot(request(Method::GET, "/metrics"))
            .await
            .unwrap();

        // Assert
        assert_eq!(partial.status(), StatusCode::OK);
        let body = response_text(partial).await;
        assert_scrape_counts(&body, 2, 2);
        assert!(body.contains(r#"device_name="good"} 88"#));
        assert!(body.contains(r#"device_name="cached"} 55"#));
        assert!(!body.contains("limited"));
        assert!(!body.contains("skipped"));
        assert_no_upstream_details(&body, &values);
        assert_eq!(api.requests().len(), 4);
    }
    tokio::time::advance(Duration::from_secs(1)).await;
    let recovered = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();
    assert_eq!(recovered.status(), StatusCode::OK);
    let body = response_text(recovered).await;
    assert_scrape_counts(&body, 4, 0);
    assert!(body.contains(r#"device_name="limited"} 77"#));
    assert!(body.contains(r#"device_name="skipped"} 66"#));
    let paths: Vec<_> = api
        .requests()
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert_eq!(
        paths,
        [
            "/v1.1/devices/cached/status",
            "/v1.1/devices",
            "/v1.1/devices/good/status",
            "/v1.1/devices/limited/status",
            "/v1.1/devices/limited/status",
            "/v1.1/devices/skipped/status",
        ]
    );
}

/// 一覧取得時の利用制限が cache 無効時も全 API に適用されること。
/// Arrange: 各種 Retry-After と 90 秒の上限を持つ API が用意されること。
/// Act: 制限終了直前に別の URL が要求され、終了時に一覧が再取得されること。
/// Assert: 正の秒数・既定時間・上限のいずれかが適用され、制限中の通信が抑止されること。
#[tokio::test(start_paused = true)]
async fn retry_after_respects_seconds_fallback_and_configured_cap_without_cache() {
    // Arrange
    let _clock = ControlledClock::new();
    let mut values = configuration();
    values.insert("CACHE_EXPIRE_SECOND".to_owned(), "0".to_owned());
    values.insert("RATE_LIMIT_MAX_SECOND".to_owned(), "90".to_owned());
    for (header, seconds) in [
        (Some("7"), 7),
        (None, 60),
        (Some("raw-upstream-detail"), 60),
        (Some("0"), 60),
        (Some("-5"), 60),
        (Some("1.5"), 60),
        (Some("Sun, 06 Nov 1994 08:49:37 GMT"), 60),
        (Some("120"), 90),
        (Some("99999999999999999999999999999"), 90),
    ] {
        let limited = MockResponse {
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: header.map(str::to_owned),
            body: "raw-upstream-detail".to_owned(),
        };
        let api = MockApi::new(vec![(
            "/v1.1/devices".to_owned(),
            vec![limited, meter_devices()],
        )])
        .await;
        let mut client = api.client(&values);

        // Act
        let first = client.fetch_devices().await.unwrap_err();
        tokio::time::advance(Duration::from_secs(seconds - 1)).await;
        let suppressed = client.fetch_device_status("meter").await.unwrap_err();
        tokio::time::advance(Duration::from_secs(1)).await;
        let recovered = client.fetch_devices().await.unwrap();

        // Assert
        assert!(first.to_string().contains("429"));
        assert_no_upstream_details(&format!("{first:?} {suppressed:?}"), &values);
        assert_eq!(api.requests().len(), 2, "{header:?}");
        assert_eq!(recovered[0].device_id, "meter");
    }
}

/// HTTP 日付と API の明示的な利用制限が判別されること。
/// Arrange: 将来の Retry-After を示す HTTP または API の制限応答が用意されること。
/// Act: 既定の 60 秒を過ぎた時点と指定時刻を過ぎた時点で再 scrape されること。
/// Assert: 制限中は全端末失敗の固定応答が維持され、解除後に新しい値が公開されること。
#[tokio::test(start_paused = true)]
async fn explicit_limit_responses_honor_http_dates_across_scrapes() {
    // Arrange
    let _clock = ControlledClock::new();
    for (status, body) in [
        (StatusCode::TOO_MANY_REQUESTS, json!({})),
        (StatusCode::SERVICE_UNAVAILABLE, json!({})),
        (StatusCode::OK, json!({"statusCode": 429})),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"statusCode": 190, "message": "Too Many Requests"}),
        ),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"statusCode": 190, "message": "Rate limit exceeded"}),
        ),
        (
            StatusCode::OK,
            json!({"statusCode": 190, "message": "Too Many Requests"}),
        ),
        (
            StatusCode::OK,
            json!({"statusCode": 190, "message": "Requests reached the daily limit"}),
        ),
    ] {
        let limited = MockResponse {
            status,
            retry_after: Some(httpdate::fmt_http_date(
                SystemTime::now() + Duration::from_secs(120),
            )),
            body: body.to_string(),
        };
        let api = MockApi::new(vec![
            ("/v1.1/devices".to_owned(), vec![meter_devices()]),
            (
                "/v1.1/devices/meter/status".to_owned(),
                vec![limited, status_response(json!({"battery": 77}))],
            ),
        ])
        .await;
        let app = server::router(PathBuf::new(), Some(api.client(&configuration())));

        // Act
        for seconds in [0, 90] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            let response = app
                .clone()
                .oneshot(request(Method::GET, "/metrics"))
                .await
                .unwrap();

            // Assert
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(response_text(response).await, "Internal Server Error");
            assert_eq!(api.requests().len(), 2);
        }
        tokio::time::advance(Duration::from_secs(31)).await;
        let recovered = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        assert_scrape_counts(&response_text(recovered).await, 1, 0);
        assert_eq!(api.requests().len(), 3);
    }
}

/// Retry-After のない HTTP エラーでも本文の利用制限が適用されること。
/// Arrange: API の利用制限を示す 503 と通常の 503 が用意されること。
/// Act: 失敗直後に別の端末の status が要求されること。
/// Assert: 元の HTTP status だけが診断に残り、制限を明示した場合だけ通信が抑止されること。
#[tokio::test(start_paused = true)]
async fn http_error_bodies_distinguish_rate_limits_from_device_failures() {
    // Arrange
    let _clock = ControlledClock::new();
    let values = configuration();
    for code in [429, 190] {
        let failure = MockResponse {
            status: StatusCode::SERVICE_UNAVAILABLE,
            retry_after: None,
            body: json!({"statusCode": code, "message": "raw-upstream-detail"}).to_string(),
        };
        let api = MockApi::new(vec![
            ("/v1.1/devices/first/status".to_owned(), vec![failure]),
            (
                "/v1.1/devices/next/status".to_owned(),
                vec![status_response(json!({"battery": 75}))],
            ),
        ])
        .await;
        let mut client = api.client(&values);

        // Act
        let error = client.fetch_device_status("first").await.unwrap_err();
        let next = client.fetch_device_status("next").await;

        // Assert
        assert!(error.to_string().contains("503"));
        assert_no_upstream_details(&format!("{error:?}"), &values);
        assert_eq!(next.is_err(), code == 429);
        assert_eq!(api.requests().len(), if code == 429 { 1 } else { 2 });
    }
}

/// 同時 scrape で client と cache が共有されること。
/// Arrange: 一台の Meter を返す API と共有 router が用意されること。
/// Act: 三つの metrics リクエストが同時に処理されること。
/// Assert: 全応答が同一で一覧と status は一回ずつしか取得されないこと。
#[tokio::test]
async fn concurrent_scrapes_share_the_client_and_cache() {
    // Arrange
    let api = MockApi::new(vec![
        ("/v1.1/devices".to_owned(), vec![meter_devices()]),
        (
            "/v1.1/devices/meter/status".to_owned(),
            vec![status_response(json!({"battery": 88}))],
        ),
    ])
    .await;
    let app = server::router(PathBuf::new(), Some(api.client(&configuration())));

    // Act
    let (first, second, third) = tokio::join!(
        app.clone().oneshot(request(Method::GET, "/metrics")),
        app.clone().oneshot(request(Method::GET, "/metrics")),
        app.oneshot(request(Method::GET, "/metrics")),
    );
    let responses = [first.unwrap(), second.unwrap(), third.unwrap()];
    let mut bodies = Vec::new();
    for response in responses {
        assert_eq!(response.status(), StatusCode::OK);
        bodies.push(response_text(response).await);
    }

    // Assert
    assert_scrape_counts(&bodies[0], 1, 0);
    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(bodies[1], bodies[2]);
    assert!(
        bodies[0].contains("switchbot_device_battery{device_id=\"meter\",device_name=\"居間\"} 88")
    );
    assert_eq!(api.requests().len(), 2);
}

/// API の HTTP・業務エラーと不正 JSON が cache に保存されないこと。
/// Arrange: 初回エラーと次回成功を返す status API が用意されること。
/// Act: 同一 status が二回取得されること。
/// Assert: 初回は失敗し、再取得された次回だけが成功すること。
#[tokio::test]
async fn unsuccessful_responses_are_not_cached() {
    // Arrange
    let errors = [
        MockResponse {
            retry_after: None,
            status: StatusCode::SERVICE_UNAVAILABLE,
            body: "upstream failure".to_owned(),
        },
        MockResponse::json(json!({"statusCode": 190, "body": {"battery": 1}})),
        MockResponse {
            retry_after: None,
            status: StatusCode::OK,
            body: "{broken-json".to_owned(),
        },
    ];
    for error in errors {
        let api = MockApi::new(vec![(
            "/v1.1/devices/meter/status".to_owned(),
            vec![error, status_response(json!({"battery": 88}))],
        )])
        .await;
        let mut client = api.client(&configuration());

        // Act
        let first = client.fetch_device_status("meter").await;
        let second = client.fetch_device_status("meter").await.unwrap();

        // Assert
        assert!(first.is_err());
        assert_eq!(second["body"]["battery"], 88);
        assert_eq!(api.requests().len(), 2);
    }
}

/// 端末の失敗位置と種類に関係なく正常端末だけが公開されること。
/// Arrange: 三台の先頭・中間・末尾のいずれかが各種異常を返す API が用意されること。
/// Act: metrics endpoint が呼び出されること。
/// Assert: 残りの端末まで取得され、異常端末の全サンプルと秘密値を除いた HTTP 200 が返されること。
#[tokio::test]
async fn device_failures_publish_only_healthy_metrics_in_every_list_position() {
    // Arrange
    let values = configuration();
    let ids = ["first", "middle", "last"];
    for (kind, error) in device_status_errors(&values) {
        for (failed_index, failed_id) in ids.iter().enumerate() {
            let devices: Vec<_> = ids
                .iter()
                .map(|id| json!({"deviceId": id, "deviceType": "Meter", "deviceName": id}))
                .collect();
            let mut responses = vec![(
                "/v1.1/devices".to_owned(),
                vec![devices_response(json!(devices))],
            )];
            for (index, id) in ids.iter().enumerate() {
                responses.push((
                    format!("/v1.1/devices/{id}/status"),
                    vec![if index == failed_index {
                        error.clone()
                    } else {
                        status_response(json!({"battery": 80 + index}))
                    }],
                ));
            }
            let api = MockApi::new(responses).await;
            let app = server::router(PathBuf::new(), Some(api.client(&values)));

            // Act
            let response = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();
            let status = response.status();
            let content_type = response.headers()["content-type"].clone();
            let body = response_text(response).await;

            // Assert
            let case = format!("{kind}, failed position {failed_index}");
            assert_eq!(status, StatusCode::OK, "{case}");
            assert_eq!(content_type, "text/plain; charset=utf-8", "{case}");
            let samples: Vec<_> = body
                .lines()
                .filter(|line| line.starts_with("switchbot_device_"))
                .collect();
            let expected: Vec<_> = ids
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != failed_index)
                .map(|(index, id)| {
                    format!(
                        "switchbot_device_battery{{device_id=\"{id}\",device_name=\"{id}\"}} {}",
                        80 + index
                    )
                })
                .collect();
            assert_eq!(samples, expected, "{case}");
            assert_scrape_counts(&body, 2, 1);
            assert!(!body.contains(&format!("device_id=\"{failed_id}\"")));
            assert_no_upstream_details(&body, &values);
            let paths: Vec<_> = api
                .requests()
                .into_iter()
                .map(|request| request.path)
                .collect();
            let expected_paths: Vec<_> = std::iter::once("/v1.1/devices".to_owned())
                .chain(ids.iter().map(|id| format!("/v1.1/devices/{id}/status")))
                .collect();
            assert_eq!(paths, expected_paths, "{case}");
        }
    }
}

/// 対象端末が全て失敗した場合にはメトリクスや秘密値が公開されないこと。
/// Arrange: 二台の対象端末が各種異常を返す API が用意されること。
/// Act: metrics endpoint が呼び出されること。
/// Assert: 全端末の取得が試行され HTTP 500 の固定本文だけが返されること。
#[tokio::test]
async fn all_device_failures_return_500_without_metrics_or_credentials() {
    // Arrange
    let values = configuration();
    for (kind, error) in device_status_errors(&values) {
        let api = MockApi::new(vec![
            (
                "/v1.1/devices".to_owned(),
                vec![devices_response(json!([
                    {"deviceId": "first", "deviceType": "Meter", "deviceName": "異常1"},
                    {"deviceId": "second", "deviceType": "Meter", "deviceName": "異常2"}
                ]))],
            ),
            ("/v1.1/devices/first/status".to_owned(), vec![error.clone()]),
            ("/v1.1/devices/second/status".to_owned(), vec![error]),
        ])
        .await;
        let app = server::router(PathBuf::new(), Some(api.client(&values)));

        // Act
        let response = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();
        let status = response.status();
        let body = response_text(response).await;

        // Assert
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{kind}");
        assert_eq!(body, "Internal Server Error", "{kind}");
        assert!(!body.contains("switchbot_device_battery"));
        assert_no_upstream_details(&body, &values);
        assert_eq!(api.requests().len(), 3, "{kind}");
    }
}

/// 認証の HTTP エラーでは正常端末があっても scrape 全体が失敗すること。
/// Arrange: 三台の各位置で HTTP 401 または 403 を返す API が用意されること。
/// Act: metrics endpoint が呼び出されること。
/// Assert: 取得済みの正常サンプルや秘密値を含めず HTTP 500 の固定本文が返されること。
#[tokio::test]
async fn authentication_failures_reject_the_whole_scrape_after_any_partial_success() {
    // Arrange
    let values = configuration();
    let ids = ["first", "middle", "last"];
    for auth_status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        for (failed_index, _) in ids.iter().enumerate() {
            let devices: Vec<_> = ids
                .iter()
                .map(|id| json!({"deviceId": id, "deviceType": "Meter", "deviceName": id}))
                .collect();
            let mut responses = vec![(
                "/v1.1/devices".to_owned(),
                vec![devices_response(json!(devices))],
            )];
            for (index, id) in ids.iter().enumerate() {
                responses.push((
                    format!("/v1.1/devices/{id}/status"),
                    vec![if index == failed_index {
                        MockResponse {
                            retry_after: None,
                            status: auth_status,
                            body: format!(
                                "raw-upstream-detail: {} {}",
                                values["SWITCHBOT_API_TOKEN"], values["SWITCHBOT_API_SECRET"]
                            ),
                        }
                    } else {
                        status_response(json!({"battery": 88}))
                    }],
                ));
            }
            let api = MockApi::new(responses).await;
            let app = server::router(PathBuf::new(), Some(api.client(&values)));

            // Act
            let response = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();
            let status = response.status();
            let body = response_text(response).await;

            // Assert
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(body, "Internal Server Error");
            assert_no_upstream_details(&body, &values);
            let paths: Vec<_> = api
                .requests()
                .into_iter()
                .map(|request| request.path)
                .collect();
            let expected_prefix: Vec<_> = std::iter::once("/v1.1/devices".to_owned())
                .chain(
                    ids[..=failed_index]
                        .iter()
                        .map(|id| format!("/v1.1/devices/{id}/status")),
                )
                .collect();
            assert!(paths.starts_with(&expected_prefix));
        }
    }
}

/// 一覧の取得エラーは正常な空一覧として扱われないこと。
/// Arrange: HTTP・業務エラー・不正 JSON を返す一覧 API が用意されること。
/// Act: metrics endpoint が呼び出されること。
/// Assert: status API を呼ばず秘密値を含まない HTTP 500 の固定本文が返されること。
#[tokio::test]
async fn device_list_request_errors_fail_the_scrape_without_fetching_status() {
    // Arrange
    let values = configuration();
    let private_details = format!(
        "raw-upstream-detail: {} {}",
        values["SWITCHBOT_API_TOKEN"], values["SWITCHBOT_API_SECRET"]
    );
    let mut errors = vec![
        MockResponse::json(json!({"statusCode": 190, "message": private_details})),
        MockResponse {
            retry_after: None,
            status: StatusCode::OK,
            body: format!("{{broken-json {private_details}"),
        },
    ];
    errors.extend(
        [
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
        ]
        .map(|status| MockResponse {
            retry_after: None,
            status,
            body: private_details.clone(),
        }),
    );
    for error in errors {
        let api = MockApi::new(vec![("/v1.1/devices".to_owned(), vec![error])]).await;
        let app = server::router(PathBuf::new(), Some(api.client(&values)));

        // Act
        let response = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();
        let status = response.status();
        let body = response_text(response).await;

        // Assert
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, "Internal Server Error");
        assert_no_upstream_details(&body, &values);
        assert_eq!(api.requests().len(), 1);
    }
}

/// 対象端末がない場合には全ての集計値がゼロで公開されること。
/// Arrange: 空一覧または対象外・種類欠落・赤外線だけの一覧が用意されること。
/// Act: metrics endpoint が呼び出されること。
/// Assert: status API を呼ばず端末サンプルなしの HTTP 200 が返されること。
#[tokio::test]
async fn no_supported_devices_return_200_with_zero_counts() {
    // Arrange
    for devices in [
        json!([]),
        json!([
            {"deviceId": "unknown", "deviceType": "Future Device", "deviceName": "対象外"},
            {"deviceId": "missing", "deviceName": "種類なし"},
        ]),
    ] {
        let list = MockResponse::json(json!({"statusCode": 100, "body": {
            "deviceList": devices,
            "infraredRemoteList": [{"deviceId": "infrared", "deviceType": "Remote", "deviceName": "赤外線"}],
        }}));
        let api = MockApi::new(vec![("/v1.1/devices".to_owned(), vec![list])]).await;
        let app = server::router(PathBuf::new(), Some(api.client(&configuration())));

        // Act
        let response = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();
        let status = response.status();
        let body = response_text(response).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
        assert_no_device_samples(&body);
        assert_scrape_counts(&body, 0, 0);
        assert_eq!(api.requests().len(), 1);
    }
}

/// 取得に成功した空の status は全端末失敗として扱われないこと。
/// Arrange: 一台が失敗し別の一台が有効な空オブジェクトを返す API が用意されること。
/// Act: metrics endpoint が呼び出されること。
/// Assert: 端末サンプルがなくても成功と失敗が一件ずつ集計された HTTP 200 が返されること。
#[tokio::test]
async fn a_valid_status_without_metric_fields_counts_as_a_successful_device() {
    // Arrange
    let api = MockApi::new(vec![
        (
            "/v1.1/devices".to_owned(),
            vec![devices_response(json!([
                {"deviceId": "broken", "deviceType": "Meter", "deviceName": "異常"},
                {"deviceId": "empty", "deviceType": "Meter", "deviceName": "欠測"},
            ]))],
        ),
        (
            "/v1.1/devices/broken/status".to_owned(),
            vec![MockResponse {
                retry_after: None,
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: "upstream failure".to_owned(),
            }],
        ),
        (
            "/v1.1/devices/empty/status".to_owned(),
            vec![status_response(json!({}))],
        ),
    ])
    .await;
    let app = server::router(PathBuf::new(), Some(api.client(&configuration())));

    // Act
    let response = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();
    let status = response.status();
    let body = response_text(response).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert_no_device_samples(&body);
    assert_scrape_counts(&body, 1, 1);
    assert_eq!(api.requests().len(), 3);
}

/// 端末の失敗だけが再試行され TTL 内の正常 cache が保持されること。
/// Arrange: 正常端末と各種失敗から次回回復する端末、および 10 秒 TTL が用意されること。
/// Act: 部分成功の一秒後に同じ endpoint が再 scrape されること。
/// Assert: 一覧と正常値を再取得せず、失敗端末だけが回復した HTTP 200 が返されること。
#[tokio::test(start_paused = true)]
async fn failed_device_statuses_are_retried_without_discarding_healthy_cache() {
    // Arrange
    let _clock = ControlledClock::new();
    let mut values = configuration();
    values.insert("CACHE_EXPIRE_SECOND".to_owned(), "10".to_owned());
    for (kind, error) in device_status_errors(&values) {
        let api = MockApi::new(vec![
            (
                "/v1.1/devices".to_owned(),
                vec![devices_response(json!([
                    {"deviceId": "good", "deviceType": "Meter", "deviceName": "正常"},
                    {"deviceId": "broken", "deviceType": "Meter", "deviceName": "回復"},
                ]))],
            ),
            (
                "/v1.1/devices/good/status".to_owned(),
                vec![
                    status_response(json!({"battery": 88})),
                    status_response(json!({"battery": 11})),
                ],
            ),
            (
                "/v1.1/devices/broken/status".to_owned(),
                vec![error, status_response(json!({"battery": 77}))],
            ),
        ])
        .await;
        let app = server::router(PathBuf::new(), Some(api.client(&values)));
        let initial = app
            .clone()
            .oneshot(request(Method::GET, "/metrics"))
            .await
            .unwrap();
        let initial_status = initial.status();
        let initial_body = response_text(initial).await;

        // Act
        tokio::time::advance(Duration::from_secs(1)).await;
        let recovered = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();
        let recovered_status = recovered.status();
        let recovered_body = response_text(recovered).await;

        // Assert
        assert_eq!(initial_status, StatusCode::OK, "{kind}");
        assert!(initial_body.contains("device_id=\"good\",device_name=\"正常\"} 88"));
        assert_scrape_counts(&initial_body, 1, 1);
        assert!(!initial_body.contains("device_id=\"broken\""));
        assert_eq!(recovered_status, StatusCode::OK, "{kind}");
        assert_scrape_counts(&recovered_body, 2, 0);
        assert!(recovered_body.contains("device_id=\"good\",device_name=\"正常\"} 88"));
        assert!(recovered_body.contains("device_id=\"broken\",device_name=\"回復\"} 77"));
        assert_no_upstream_details(&initial_body, &values);
        assert_no_upstream_details(&recovered_body, &values);
        let paths: Vec<_> = api
            .requests()
            .into_iter()
            .map(|request| request.path)
            .collect();
        assert_eq!(
            paths,
            [
                "/v1.1/devices",
                "/v1.1/devices/good/status",
                "/v1.1/devices/broken/status",
                "/v1.1/devices/broken/status",
            ],
            "{kind}"
        );
    }
}

/// 不正な一覧の値が診断用のエラー詳細へ含まれないこと。
/// Arrange: 認証値と端末情報を含む不正な文字列・配列・項目が用意されること。
/// Act: 一覧の取得とエラーの通常・デバッグ表示が実行されること。
/// Assert: 失敗理由が示され、入力値がどちらの表示にも含まれないこと。
#[tokio::test]
async fn malformed_device_list_diagnostics_do_not_disclose_upstream_values() {
    // Arrange
    let values = configuration();
    let private_details = format!(
        "raw-upstream-detail {} {} private-device-id 私室の端末",
        values["SWITCHBOT_API_TOKEN"], values["SWITCHBOT_API_SECRET"]
    );
    for devices in [
        json!(private_details),
        json!([private_details]),
        json!(987654321),
        json!([{"deviceId": 987654321, "deviceName": "私室の端末"}]),
        json!([{"deviceId": [private_details], "deviceName": "私室の端末"}]),
    ] {
        let api = MockApi::new(vec![(
            "/v1.1/devices".to_owned(),
            vec![devices_response(devices)],
        )])
        .await;

        // Act
        let error = api.client(&values).fetch_devices().await.unwrap_err();
        let diagnostic = format!("{error:#}\n{error:?}");

        // Assert
        assert!(diagnostic.contains("Invalid SwitchBot device list"));
        assert_no_upstream_details(&diagnostic, &values);
        assert!(!diagnostic.contains("private-device-id"));
        assert!(!diagnostic.contains("私室の端末"));
        assert!(!diagnostic.contains("987654321"));
    }
}

/// HTTP の理由句や本文読込失敗の URL が診断へ含まれないこと。
/// Arrange: 機微値を含む理由句と途中で切れた本文を返すローカル API が用意されること。
/// Act: 端末 ID を指定して status の取得が実行されること。
/// Assert: HTTP status または本文読込の失敗が示され、応答値と端末 ID が含まれないこと。
#[tokio::test]
async fn upstream_http_and_body_error_diagnostics_do_not_disclose_device_details() {
    // Arrange
    let values = configuration();
    let private_details = format!(
        "raw-upstream-detail {} {} private-device-name",
        values["SWITCHBOT_API_TOKEN"], values["SWITCHBOT_API_SECRET"]
    );
    let mut responses: Vec<_> = [401, 403, 503]
        .map(|code| {
            (
                format!(
                    "HTTP/1.1 {code} {private_details}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                code.to_string(),
            )
        })
        .into();
    responses.push((
        "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{".to_owned(),
        "Could not read SwitchBot response".to_owned(),
    ));
    for (response, expected) in responses {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url =
            reqwest::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let mut buffer = [0; 1024];
                let count = stream.read(&mut buffer).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&buffer[..count]);
            }
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let mut client =
            Switchbot::with_base_url(Config::from_values(&values).unwrap(), url).unwrap();

        // Act
        let error = client
            .fetch_device_status("private-device-id/token?secret")
            .await
            .unwrap_err();
        let diagnostic = format!("{error:#}\n{error:?}");
        server.await.unwrap();

        // Assert
        assert!(diagnostic.contains(&expected), "{diagnostic}");
        assert_no_upstream_details(&diagnostic, &values);
        assert!(!diagnostic.contains("private-device-id"));
        assert!(!diagnostic.contains("private-device-name"));
    }
}

/// timeout の診断へ要求 URL の端末 ID が含まれないこと。
/// Arrange: 応答しない API と短い request timeout が用意されること。
/// Act: 端末 status が取得されること。
/// Assert: 通信失敗が返され、診断のどの表示にも端末 ID が含まれないこと。
#[tokio::test]
async fn request_timeout_diagnostics_do_not_disclose_device_identifiers() {
    // Arrange
    let api = MockApi::new(vec![]).await;
    api.state.stalled.store(true, Ordering::Relaxed);
    let mut values = configuration();
    values.insert("API_TIMEOUT_SECOND".to_owned(), "0.01".to_owned());

    // Act
    let error = api
        .client(&values)
        .fetch_device_status("private-device-id")
        .await
        .unwrap_err();
    let diagnostic = format!("{error:#}\n{error:?}");

    // Assert
    assert!(diagnostic.contains("SwitchBot API request failed"));
    assert!(!diagnostic.contains("private-device-id"));
    assert_no_upstream_details(&diagnostic, &values);
}

/// 不正な一覧形式が成功や cache として扱われず次回に再取得されること。
/// Arrange: 不正な文字列・配列・必須項目と次回の正常な空一覧が用意されること。
/// Act: metrics endpoint が二回呼び出されること。
/// Assert: 初回は HTTP 500、次回は一覧が再取得され集計値ゼロが返されること。
#[tokio::test]
async fn malformed_device_lists_fail_the_scrape_and_are_retried() {
    // Arrange
    for value in [
        json!({}),
        json!({"body": {}}),
        json!({"body": {"deviceList": null}}),
        json!({"body": {"deviceList": [{"deviceId": "no-name"}]}}),
        json!({"body": {"deviceList": "private-device-id"}}),
        json!({"body": {"deviceList": ["private-device-id"]}}),
    ] {
        let api = MockApi::new(vec![(
            "/v1.1/devices".to_owned(),
            vec![MockResponse::json(value), devices_response(json!([]))],
        )])
        .await;
        let app = server::router(PathBuf::new(), Some(api.client(&configuration())));

        // Act
        let response = app
            .clone()
            .oneshot(request(Method::GET, "/metrics"))
            .await
            .unwrap();
        let recovered = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(response_text(response).await, "Internal Server Error");
        assert_eq!(recovered.status(), StatusCode::OK);
        let body = response_text(recovered).await;
        assert_no_device_samples(&body);
        assert_scrape_counts(&body, 0, 0);
        assert_eq!(api.requests().len(), 2);
    }
}

/// GET・HEAD のメトリクスと OPTIONS・未知 path・拒否 method が維持されること。
/// Arrange: 一台の Meter を返す router が用意されること。
/// Act: 各 HTTP method と path が呼び出されること。
/// Assert: 公開ルートの status・content type・Allow・HEAD 本文が保たれること。
#[tokio::test]
async fn http_routes_preserve_methods_headers_and_head_semantics() {
    // Arrange
    let api = MockApi::new(vec![
        ("/v1.1/devices".to_owned(), vec![meter_devices()]),
        (
            "/v1.1/devices/meter/status".to_owned(),
            vec![status_response(json!({"battery": 88}))],
        ),
    ])
    .await;
    let app = server::router(PathBuf::new(), Some(api.client(&configuration())));

    // Act
    let options = app
        .clone()
        .oneshot(request(Method::OPTIONS, "/metrics"))
        .await
        .unwrap();
    let missing = app
        .clone()
        .oneshot(request(Method::GET, "/missing"))
        .await
        .unwrap();
    let method = app
        .clone()
        .oneshot(request(Method::POST, "/metrics"))
        .await
        .unwrap();
    let before_scrape = api.requests().len();
    let get = app
        .clone()
        .oneshot(request(Method::GET, "/metrics"))
        .await
        .unwrap();
    let head = app
        .oneshot(request(Method::HEAD, "/metrics"))
        .await
        .unwrap();

    // Assert
    assert_eq!(options.status(), StatusCode::OK);
    assert_eq!(options.headers()["allow"], "GET, HEAD, OPTIONS");
    assert_eq!(response_text(options).await, "");
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(method.status(), StatusCode::METHOD_NOT_ALLOWED);
    let allow = method.headers()["allow"].to_str().unwrap();
    assert!(allow.contains("GET") && allow.contains("HEAD") && allow.contains("OPTIONS"));
    assert_eq!(before_scrape, 0);
    assert_eq!(get.status(), StatusCode::OK);
    assert_eq!(get.headers()["content-type"], "text/plain; charset=utf-8");
    assert!(
        response_text(get)
            .await
            .contains("switchbot_device_battery")
    );
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers()["content-type"], "text/plain; charset=utf-8");
    assert_eq!(response_text(head).await, "");
    assert_eq!(api.requests().len(), 2);
}

/// 停止した API 応答が設定 timeout で中断されること。
/// Arrange: 応答しないローカル API と 2 秒 timeout が用意されること。
/// Act: metrics 取得中に仮想時刻が timeout まで進められること。
/// Assert: HTTP 500 の固定本文が返り秘密値が公開されないこと。
#[tokio::test(start_paused = true)]
async fn stalled_api_response_is_aborted_at_the_configured_timeout() {
    // Arrange
    let _clock = ControlledClock::new();
    let mut values = configuration();
    values.insert("API_TIMEOUT_SECOND".to_owned(), "2".to_owned());
    let api = MockApi::new(vec![]).await;
    api.state.stalled.store(true, Ordering::Relaxed);
    let app = server::router(PathBuf::new(), Some(api.client(&values)));
    let pending = tokio::spawn(app.oneshot(request(Method::GET, "/metrics")));
    api.wait_for_requests(1).await;

    // Act
    let before_timeout = !pending.is_finished();
    tokio::time::advance(Duration::from_secs(2)).await;
    let response = pending.await.unwrap().unwrap();
    let status = response.status();
    let body = response_text(response).await;

    // Assert
    assert!(before_timeout);
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, "Internal Server Error");
    assert!(!body.contains(&values["SWITCHBOT_API_TOKEN"]));
    assert!(!body.contains(&values["SWITCHBOT_API_SECRET"]));
    assert_eq!(api.requests().len(), 1);
}

/// 先頭端末の timeout 後にも次の正常端末のメトリクスが公開されること。
/// Arrange: 応答しない先頭端末と正常な次端末、および 2 秒 timeout が用意されること。
/// Act: status の取得中に仮想時刻が timeout まで進められること。
/// Assert: 次端末まで取得され、停止した端末と秘密値を除いた HTTP 200 が返されること。
#[tokio::test(start_paused = true)]
async fn a_timed_out_device_does_not_prevent_later_device_metrics() {
    // Arrange
    let _clock = ControlledClock::new();
    let mut values = configuration();
    values.insert("API_TIMEOUT_SECOND".to_owned(), "2".to_owned());
    let api = MockApi::new(vec![
        (
            "/v1.1/devices".to_owned(),
            vec![devices_response(json!([
                {"deviceId": "stalled", "deviceType": "Meter", "deviceName": "停止"},
                {"deviceId": "good", "deviceType": "Meter", "deviceName": "正常"},
            ]))],
        ),
        (
            "/v1.1/devices/good/status".to_owned(),
            vec![status_response(json!({"battery": 88}))],
        ),
    ])
    .await;
    *api.state.stalled_path.lock().unwrap() = Some("/v1.1/devices/stalled/status".to_owned());
    let app = server::router(PathBuf::new(), Some(api.client(&values)));
    let pending = tokio::spawn(app.oneshot(request(Method::GET, "/metrics")));
    api.wait_for_requests(2).await;

    // Act
    let before_timeout = !pending.is_finished();
    tokio::time::advance(Duration::from_secs(2)).await;
    let response = pending.await.unwrap().unwrap();
    let status = response.status();
    let body = response_text(response).await;

    // Assert
    assert!(before_timeout);
    assert_eq!(status, StatusCode::OK);
    let samples: Vec<_> = body
        .lines()
        .filter(|line| line.starts_with("switchbot_device_"))
        .collect();
    assert_eq!(
        samples,
        ["switchbot_device_battery{device_id=\"good\",device_name=\"正常\"} 88",]
    );
    assert_scrape_counts(&body, 1, 1);
    assert!(!body.contains("device_id=\"stalled\""));
    assert_no_upstream_details(&body, &values);
    let paths: Vec<_> = api
        .requests()
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert_eq!(
        paths,
        [
            "/v1.1/devices",
            "/v1.1/devices/stalled/status",
            "/v1.1/devices/good/status",
        ]
    );
}

/// cache 期限後の全端末失敗で古いメトリクスが公開されず再試行できること。
/// Arrange: 初回正常・期限後失敗・次回回復の status と 10 秒 TTL が用意されること。
/// Act: 仮想時刻が期限を超えてから失敗時と回復時に再 scrape されること。
/// Assert: 全端末失敗では固定本文の HTTP 500 が返り、再試行時に新しい値だけが返されること。
#[tokio::test(start_paused = true)]
async fn expired_cache_does_not_mask_an_upstream_failure() {
    // Arrange
    let _clock = ControlledClock::new();
    let mut values = configuration();
    values.insert("CACHE_EXPIRE_SECOND".to_owned(), "10".to_owned());
    let api = MockApi::new(vec![
        ("/v1.1/devices".to_owned(), vec![meter_devices()]),
        (
            "/v1.1/devices/meter/status".to_owned(),
            vec![
                status_response(json!({"battery": 88})),
                MockResponse {
                    retry_after: None,
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    body: "unavailable".to_owned(),
                },
                status_response(json!({"battery": 70})),
            ],
        ),
    ])
    .await;
    let mut client = api.client(&values);
    let initial = client.fetch_metrics().await.unwrap().render();
    let app = server::router(PathBuf::new(), Some(client));

    // Act
    tokio::time::advance(Duration::from_secs(11)).await;
    let response = app
        .clone()
        .oneshot(request(Method::GET, "/metrics"))
        .await
        .unwrap();
    let status = response.status();
    let body = response_text(response).await;
    let requests_after_failure = api.requests().len();
    let recovered = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();
    let recovered_status = recovered.status();
    let recovered_body = response_text(recovered).await;

    // Assert
    assert!(initial.contains("device_name=\"居間\"} 88"));
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, "Internal Server Error");
    assert!(!body.contains("switchbot_device_battery"));
    assert_eq!(requests_after_failure, 4);
    assert_eq!(recovered_status, StatusCode::OK);
    assert!(recovered_body.contains("device_name=\"居間\"} 70"));
    assert!(!recovered_body.contains("device_name=\"居間\"} 88"));
    assert_eq!(api.requests().len(), 5);
}

/// cache 期限後の失敗端末には古い値で補完せず、正常値と回復した値だけが公開されること。
/// Arrange: 二台の初回正常値と、一台の期限後の各種失敗・回復が用意されること。
/// Act: 10 秒 TTL を超えて部分成功が取得され、直後に同じ endpoint が再 scrape されること。
/// Assert: 失敗端末の古い全サンプルが省かれ、正常 cache を保った再試行で新しい値が返されること。
#[tokio::test(start_paused = true)]
async fn expired_device_failures_omit_stale_samples_and_retry_without_refetching_healthy_cache() {
    // Arrange
    let _clock = ControlledClock::new();
    let mut values = configuration();
    values.insert("CACHE_EXPIRE_SECOND".to_owned(), "10".to_owned());
    for (kind, error) in device_status_errors(&values) {
        let api = MockApi::new(vec![
            (
                "/v1.1/devices".to_owned(),
                vec![devices_response(json!([
                    {"deviceId": "good", "deviceType": "Meter", "deviceName": "正常"},
                    {"deviceId": "broken", "deviceType": "Meter", "deviceName": "回復"},
                ]))],
            ),
            (
                "/v1.1/devices/good/status".to_owned(),
                vec![
                    status_response(json!({"battery": 88})),
                    status_response(json!({"battery": 90})),
                    status_response(json!({"battery": 11})),
                ],
            ),
            (
                "/v1.1/devices/broken/status".to_owned(),
                vec![
                    status_response(json!({"battery": 66, "humidity": 50})),
                    error,
                    status_response(json!({"battery": 77})),
                ],
            ),
        ])
        .await;
        let app = server::router(PathBuf::new(), Some(api.client(&values)));
        let initial = app
            .clone()
            .oneshot(request(Method::GET, "/metrics"))
            .await
            .unwrap();
        let initial_status = initial.status();
        let initial_body = response_text(initial).await;

        // Act
        tokio::time::advance(Duration::from_secs(11)).await;
        let partial = app
            .clone()
            .oneshot(request(Method::GET, "/metrics"))
            .await
            .unwrap();
        let partial_status = partial.status();
        let partial_body = response_text(partial).await;
        let recovered = app.oneshot(request(Method::GET, "/metrics")).await.unwrap();
        let recovered_status = recovered.status();
        let recovered_body = response_text(recovered).await;

        // Assert
        assert_eq!(initial_status, StatusCode::OK, "{kind}");
        assert!(initial_body.contains("device_id=\"good\",device_name=\"正常\"} 88"));
        assert!(initial_body.contains("device_id=\"broken\",device_name=\"回復\"} 66"));
        assert_eq!(partial_status, StatusCode::OK, "{kind}");
        assert_scrape_counts(&partial_body, 1, 1);
        let partial_samples: Vec<_> = partial_body
            .lines()
            .filter(|line| line.starts_with("switchbot_device_"))
            .collect();
        assert_eq!(
            partial_samples,
            ["switchbot_device_battery{device_id=\"good\",device_name=\"正常\"} 90",],
            "{kind}"
        );
        assert_eq!(recovered_status, StatusCode::OK, "{kind}");
        assert_scrape_counts(&recovered_body, 2, 0);
        let recovered_samples: Vec<_> = recovered_body
            .lines()
            .filter(|line| line.starts_with("switchbot_device_"))
            .collect();
        assert_eq!(
            recovered_samples,
            [
                "switchbot_device_battery{device_id=\"good\",device_name=\"正常\"} 90",
                "switchbot_device_battery{device_id=\"broken\",device_name=\"回復\"} 77",
            ],
            "{kind}"
        );
        assert_no_upstream_details(&partial_body, &values);
        assert_no_upstream_details(&recovered_body, &values);
        let paths: Vec<_> = api
            .requests()
            .into_iter()
            .map(|request| request.path)
            .collect();
        assert_eq!(
            paths,
            [
                "/v1.1/devices",
                "/v1.1/devices/good/status",
                "/v1.1/devices/broken/status",
                "/v1.1/devices",
                "/v1.1/devices/good/status",
                "/v1.1/devices/broken/status",
                "/v1.1/devices/broken/status",
            ],
            "{kind}"
        );
    }
}
