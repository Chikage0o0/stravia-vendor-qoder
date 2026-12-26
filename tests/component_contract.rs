use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use md5::{Digest, Md5};
use parking_lot::Mutex;
use serde_json::{Value, json};
use stravia_protocol_codec::transform::ProtocolTransform;
use stravia_runtime_contract::protocol::ir::AiErrorKind;
use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_vendor_common::common;
use stravia_vendor_runtime::{
    HostFailure, HostHttpResponse, HostServices, HostWebSocket, LoadedPlugin, LogLevel,
    OperationScope, RuntimeError, RuntimeEvent, VendorRuntime,
};
use stravia_vendor_sdk::net::{ConnectRequest, Field, Options, Request as HttpRequest};
use stravia_vendor_sdk::{
    AllowanceRequest, AuthRequest, AuthResponse, AuthStep, ConnectionCheckRequest,
    ConnectionCheckVerification, DiscoverRequest, ErrorKind, OperationInput, OperationOutput,
    ProviderSnapshot,
};

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    chunks: Mutex<VecDeque<Vec<u8>>>,
}

impl Reply {
    fn json(body: Value) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            chunks: Mutex::new(VecDeque::from([serde_json::to_vec(&body).unwrap()])),
        }
    }
    fn status(status: u16, body: Value) -> Self {
        Self {
            status,
            ..Self::json(body)
        }
    }
    fn encoded(body: Value) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            chunks: Mutex::new(VecDeque::from([reference_encode(
                &serde_json::to_vec(&body).unwrap(),
            )])),
        }
    }
    fn raw(body: &str) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            chunks: Mutex::new(VecDeque::from([body.as_bytes().to_vec()])),
        }
    }
    fn stream(body: &str, chunk_size: usize) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            chunks: Mutex::new(
                body.as_bytes()
                    .chunks(chunk_size)
                    .map(<[u8]>::to_vec)
                    .collect(),
            ),
        }
    }
}

#[async_trait]
impl HostHttpResponse for Reply {
    async fn status(&self) -> Result<u16, HostFailure> {
        Ok(self.status)
    }
    async fn headers(&self) -> Result<Vec<Field>, HostFailure> {
        Ok(self
            .headers
            .iter()
            .map(|(name, value)| Field {
                name: name.clone(),
                bytes: value.as_bytes().to_vec(),
            })
            .collect())
    }
    async fn read_body(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(self.chunks.lock().pop_front())
    }
}

struct LocalUpstream {
    origins: Vec<String>,
    shapes: std::collections::BTreeSet<String>,
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<HttpRequest>>,
    state: Mutex<Option<Vec<u8>>>,
    events: Mutex<Vec<RuntimeEvent>>,
}

impl LocalUpstream {
    fn new(plugin: &LoadedPlugin, origins: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            origins: origins.iter().map(|origin| (*origin).into()).collect(),
            shapes: plugin
                .descriptor()
                .egress_shapes
                .iter()
                .map(|shape| format!("plugin:{}", shape.name))
                .collect(),
            replies: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
            state: Mutex::new(None),
            events: Mutex::new(Vec::new()),
        })
    }
    fn reply(&self, value: Reply) {
        self.replies.lock().push_back(value);
    }
    fn scope(self: &Arc<Self>) -> OperationScope {
        OperationScope::new(
            self.clone(),
            CancellationToken::new(),
            Deadline::from_now(Duration::from_secs(30)),
            1,
        )
    }
}

#[async_trait]
impl HostServices for LocalUpstream {
    fn validate_net_option(
        &self,
        key: &str,
        value: &str,
    ) -> Result<(), stravia_vendor_sdk::net::OptionError> {
        use stravia_vendor_sdk::net;
        net::validate_host_option(key, value)?;
        if key == net::keys::SHAPE && value != "default" && !self.shapes.contains(value) {
            return Err(net::OptionError {
                key: key.into(),
                value: value.into(),
            });
        }
        Ok(())
    }

    fn http_start(
        &self,
        request: HttpRequest,
        options: Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        assert_eq!(
            options
                .iter()
                .find(|(key, _)| *key == stravia_vendor_sdk::net::keys::SHAPE)
                .map(|(_, value)| value),
            Some("plugin:qoder-cli"),
            "outbound HTTP must select the plugin-owned shape"
        );
        let signed_get = request.method == "GET"
            && request
                .headers
                .get("Authorization")
                .is_some_and(|value| value.starts_with(b"Bearer COSY."));
        assert_eq!(
            request.headers.get("Accept-Encoding"),
            Some(if signed_get {
                b"identity".as_slice()
            } else {
                b"gzip, deflate, br, zstd".as_slice()
            })
        );
        let url = url::Url::parse(&request.url).unwrap();
        assert!(
            self.origins.contains(&url.origin().ascii_serialization()),
            "HTTP destination must be declared and approved"
        );
        self.requests.lock().push(request);
        Ok(Arc::new(
            self.replies
                .lock()
                .pop_front()
                .expect("unexpected HTTP request or retry"),
        ))
    }
    async fn ws_connect(
        &self,
        _: ConnectRequest,
        _: Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        Err(HostFailure::new(
            ErrorKind::Unsupported,
            "WebSocket is not allowed in this contract",
        ))
    }
    async fn read_private_state(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        Ok(self.state.lock().clone())
    }
    async fn write_private_state(&self, bytes: Vec<u8>) -> Result<(), HostFailure> {
        *self.state.lock() = Some(bytes);
        Ok(())
    }
    async fn emit_event(&self, event: RuntimeEvent) -> Result<(), HostFailure> {
        self.events.lock().push(event);
        Ok(())
    }
    fn log(&self, _: LogLevel, _: &str) {}
    fn generation_is_current(&self, generation: u64) -> bool {
        generation == 1
    }
}

#[derive(Clone, Copy)]
struct RegionFixture {
    channel: &'static str,
    infer: &'static str,
    openapi: &'static str,
    center: &'static str,
    web: &'static str,
}

const REGIONS: [RegionFixture; 2] = [
    RegionFixture {
        channel: "cn",
        infer: "https://gateway.qoder.com.cn",
        openapi: "https://openapi.qoder.com.cn",
        center: "https://gateway.qoder.com.cn",
        web: "https://qoder.cn",
    },
    RegionFixture {
        channel: "global",
        infer: "https://api.qoder.sh",
        openapi: "https://openapi.qoder.sh",
        center: "https://center.qoder.sh",
        web: "https://qoder.com",
    },
];

const SESSION_AFFINITY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
// 独立 SHA-256 / UUID 计算向量，不调用插件映射函数。
const NATIVE_SESSION_ID: &str = "da1d99f3-7262-418d-8e46-1c89789b4de3";

fn snapshot(region: RegionFixture) -> ProviderSnapshot {
    ProviderSnapshot {
        provider_id: "qoder".into(),
        channel: region.channel.into(),
        base_url: region.infer.into(),
        protocol: "openai-compatible".into(),
        options: BTreeMap::new(),
        credentials: BTreeMap::new(),
        model: Some("synthetic-model".into()),
        model_metadata: None,
        client_headers: Vec::new(),
        operation_metadata: BTreeMap::from([(
            "client_conversation_id".into(),
            json!(SESSION_AFFINITY),
        )]),
    }
}

fn artifact() -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/wasm32-wasip2/release/stravia_vendor_qoder.wasm"),
    )
    .expect("build the release wasm32-wasip2 component first")
}

async fn run(
    runtime: &VendorRuntime,
    plugin: &LoadedPlugin,
    channel: &str,
    input: OperationInput,
    scope: OperationScope,
) -> Result<OperationOutput, RuntimeError> {
    let (operation, encoded) = input
        .encode_for_host()
        .map_err(|_| RuntimeError::InvalidOutput)?;
    drop(input);
    runtime
        .execute(plugin, channel, operation, encoded, scope)
        .await
}

fn auth(provider: &ProviderSnapshot, step: AuthStep) -> OperationInput {
    OperationInput::Auth {
        provider: provider.clone(),
        request: AuthRequest { step },
    }
}

fn connection_check(provider: &ProviderSnapshot) -> OperationInput {
    OperationInput::ConnectionCheck {
        provider: provider.clone(),
        request: ConnectionCheckRequest {},
    }
}

enum CheckExpect {
    InvalidResponse,
    Auth,
    Invalid,
    Model(AiErrorKind),
}

fn expect_check_error(error: &RuntimeError, expected: CheckExpect, label: &str) {
    match expected {
        CheckExpect::InvalidResponse => assert!(
            matches!(
                error,
                RuntimeError::Plugin {
                    kind: ErrorKind::InvalidResponse,
                    ..
                }
            ),
            "{label}: {error:?}"
        ),
        CheckExpect::Auth => assert!(
            matches!(
                error,
                RuntimeError::Plugin {
                    kind: ErrorKind::Auth,
                    ..
                }
            ),
            "{label}: {error:?}"
        ),
        CheckExpect::Invalid => assert!(
            matches!(
                error,
                RuntimeError::Plugin {
                    kind: ErrorKind::Invalid,
                    ..
                }
            ),
            "{label}: {error:?}"
        ),
        CheckExpect::Model(kind) => {
            assert_eq!(error.model_error_kind(), Some(kind), "{label}: {error:?}")
        }
    }
}

fn profile_replies(local: &LocalUpstream, token: &str, refresh: &str) {
    local.reply(Reply::json(json!({"token":token,"user_id":"synthetic-user","refresh_token":refresh,"expires_in":3600,"refresh_token_expires_in":7200})));
    account_replies(local);
}

fn account_replies(local: &LocalUpstream) {
    local.reply(Reply::json(json!({"id":"synthetic-user","uid":"secondary-profile-uid","name":"Synthetic User","organization_id":"synthetic-org","organization_name":"Synthetic Organization"})));
    local.reply(Reply::json(json!({"tags":["synthetic-tag"]})));
    local.reply(Reply::encoded(json!({"result":{"status":"AGREE"}})));
}

fn credentials(output: OperationOutput) -> BTreeMap<String, Value> {
    let OperationOutput::Auth(AuthResponse::Credentials { values, .. }) = output else {
        panic!("expected stored credentials")
    };
    values
}

// Independent wire reference, derived from the official 1.1.65 synthetic oracle.
// It intentionally does not call the vendor's protocol module or reuse its tables.
const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
const SUBSTITUTION: &[u8] = b"_doRTgHZBKcGVjlvpC,@aFSx#DPuNJme&i*MzLOEn)sUrthbf%Y^w.(kIQyXqWA!$";

fn exchange_thirds(bytes: &mut [u8]) {
    let third = bytes.len() / 3;
    let end = bytes.len() - third;
    for i in 0..third {
        bytes.swap(i, end + i);
    }
}

fn reference_encode(raw: &[u8]) -> Vec<u8> {
    let mut bytes = STANDARD
        .encode(raw)
        .bytes()
        .map(|byte| SUBSTITUTION[B64.iter().position(|candidate| *candidate == byte).unwrap()])
        .collect::<Vec<_>>();
    exchange_thirds(&mut bytes);
    bytes
}

fn reference_decode(encoded: &[u8]) -> Value {
    let mut bytes = encoded.to_vec();
    exchange_thirds(&mut bytes);
    let base64 = bytes
        .into_iter()
        .map(|byte| {
            B64[SUBSTITUTION
                .iter()
                .position(|candidate| *candidate == byte)
                .expect("invalid encoded request byte")]
        })
        .collect::<Vec<_>>();
    serde_json::from_slice(&STANDARD.decode(base64).expect("invalid request base64"))
        .expect("invalid request JSON")
}

fn header<'a>(request: &'a HttpRequest, name: &str) -> &'a str {
    std::str::from_utf8(
        request
            .headers
            .get(name)
            .unwrap_or_else(|| panic!("missing {name}")),
    )
    .expect("header is UTF-8")
}

fn verify_signed(request: &HttpRequest, origin: &str, path: &str, uid: &str) -> Option<Value> {
    let url = url::Url::parse(&request.url).unwrap();
    assert_eq!(url.origin().ascii_serialization(), origin);
    assert_eq!(url.path(), format!("/algo{path}"));
    let authorization = header(request, "Authorization")
        .strip_prefix("Bearer COSY.")
        .expect("native COSY authorization");
    let (payload, signature) = authorization.rsplit_once('.').unwrap();
    let payload_json: Value = serde_json::from_slice(&STANDARD.decode(payload).unwrap()).unwrap();
    let client_version = header(request, "Cosy-Version");
    let version = semver::Version::parse(client_version).expect("stable CLI client version");
    assert!(version.pre.is_empty());
    assert_eq!(payload_json["cosyVersion"], client_version);
    assert!(
        payload_json["info"]
            .as_str()
            .is_some_and(|info| STANDARD.decode(info).is_ok())
    );
    assert_eq!(
        STANDARD.decode(header(request, "Cosy-Key")).unwrap().len(),
        128
    );
    let canonical = format!(
        "{payload}\n{}\n{}\n{}\n{path}",
        header(request, "Cosy-Key"),
        header(request, "Cosy-Date"),
        std::str::from_utf8(&request.body).unwrap()
    );
    assert_eq!(
        signature,
        format!("{:x}", Md5::digest(canonical.as_bytes())),
        "signature must cover the actual encoded body and query-free protocol path"
    );
    assert_eq!(header(request, "Cosy-User"), uid);
    if request.method == "GET" {
        assert!(
            request.body.is_empty(),
            "GET signature covers an empty body, not encoded JSON"
        );
        None
    } else {
        let body = reference_decode(&request.body);
        if let Some(business) = body.get("business") {
            assert_eq!(business["version"], client_version);
        }
        Some(body)
    }
}

fn request() -> stravia_vendor_sdk::AiRequest {
    let endpoint = common::endpoint("openai-compatible").unwrap();
    ProtocolTransform::global().bind(endpoint, endpoint).unwrap().decode_request(json!({
        "model":"client-route-name", "stream":true,
        "messages":[{"role":"user","content":"你好"}],
        "tools":[{"type":"function","function":{"name":"weather","parameters":{"type":"object","properties":{"city":{"type":"string"}}}}}]
    })).unwrap()
}

fn response_wire(output: OperationOutput) -> Value {
    let OperationOutput::Infer(response) = output else {
        panic!("expected inference output")
    };
    let endpoint = common::endpoint("openai-compatible").unwrap();
    ProtocolTransform::global()
        .bind(endpoint, endpoint)
        .unwrap()
        .encode_response(&response)
        .unwrap()
}

fn envelope(body: Value) -> String {
    format!(
        "data: {}\r\n\r\n",
        json!({"headers":{},"body":body.to_string(),"statusCodeValue":200,"statusCode":"OK"})
    )
}

fn stream(finish: bool) -> String {
    let frames = [
        json!({"id":"synthetic-chat","model":"synthetic-model","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"想"},"finish_reason":null}]}),
        json!({"id":"synthetic-chat","model":"synthetic-model","choices":[{"index":0,"delta":{"content":"你好"},"finish_reason":null}]}),
        json!({"id":"synthetic-chat","model":"synthetic-model","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_weather","type":"function","function":{"name":"weather","arguments":"{\"city\":"}}]},"finish_reason":null}]}),
        json!({"id":"synthetic-chat","model":"synthetic-model","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"杭州\"}"}}]},"finish_reason":null}]}),
        json!({"id":"synthetic-chat","model":"synthetic-model","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        json!({"id":"synthetic-chat","model":"synthetic-model","choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}),
    ];
    let mut body = String::from(": heartbeat\r\n\r\n");
    for frame in frames {
        body.push_str(&envelope(frame));
    }
    body.push_str(&format!(
        "data: {}\r\n\r\n",
        json!({"headers":{},"body":"[DONE]","statusCodeValue":200,"statusCode":"OK"})
    ));
    if finish {
        body.push_str("event: finish\r\ndata: {}\r\n\r\n");
    }
    body
}

fn catalog() -> Value {
    json!({"assistant":[
        {"key":"synthetic-model","display_name":"Synthetic Reasoning Vision","enable":true,"is_reasoning":true,"efforts":[],"is_vl":true,"max_input_tokens":32000,"max_output_tokens":4096,"source":"system","format":"openai","price_factor":0.5},
        {"key":"disabled-model","display_name":"Disabled","enable":false},
        {"key":"other-model","display_name":"Other","enable":true}
    ],"byok_enterprise":[{"key":"byok-only","display_name":"BYOK only"}]})
}

// Reusable smoke scenario (no real-account network): build the release component,
// then cargo test --test component_contract -- --ignored --nocapture.
// Both tests use LocalUpstream only: device flow/profile/rotation/isolation/revoke,
// signed catalog and quota, then byte-fragmented canonical SSE success/failure.
#[tokio::test]
#[ignore = "build the release wasm32-wasip2 component first"]
async fn regional_device_catalog_and_quota_contract() {
    let runtime = VendorRuntime::new().unwrap();
    let plugin = runtime.load(&artifact()).await.unwrap();
    assert_eq!(plugin.descriptor().vendor_id, "qoder");
    assert_eq!(
        plugin.descriptor().providers[0]
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect::<Vec<_>>(),
        ["cn", "global"]
    );
    for region in REGIONS {
        let local = LocalUpstream::new(&plugin, &[region.infer, region.openapi, region.center]);
        let mut provider = snapshot(region);
        let start = run(
            &runtime,
            &plugin,
            region.channel,
            auth(
                &provider,
                AuthStep::Start {
                    redirect_uri: String::new(),
                    state: "synthetic-host-state".into(),
                },
            ),
            local.scope(),
        )
        .await
        .unwrap();
        let OperationOutput::Auth(AuthResponse::Authorization { url, .. }) = start else {
            panic!("expected device browser authorization")
        };
        let browser = url::Url::parse(&url).unwrap();
        assert_eq!(browser.origin().ascii_serialization(), region.web);
        assert_eq!(browser.path(), "/device/selectAccounts");
        let query = browser.query_pairs().collect::<BTreeMap<_, _>>();
        assert_eq!(
            query.get("challenge_method").map(|value| value.as_ref()),
            Some("S256")
        );
        assert!(!query["challenge"].is_empty());
        assert!(!query["nonce"].is_empty());
        assert!(
            local.requests.lock().is_empty(),
            "device start must not transmit credentials"
        );

        local.reply(Reply::status(404, json!({})));
        let pending = run(
            &runtime,
            &plugin,
            region.channel,
            auth(&provider, AuthStep::Poll),
            local.scope(),
        )
        .await
        .unwrap();
        assert!(matches!(
            pending,
            OperationOutput::Auth(AuthResponse::Pending { .. })
        ));
        local.reply(Reply::json(json!({})));
        let awaiting_token = run(
            &runtime,
            &plugin,
            region.channel,
            auth(&provider, AuthStep::Poll),
            local.scope(),
        )
        .await
        .unwrap();
        assert!(matches!(
            awaiting_token,
            OperationOutput::Auth(AuthResponse::Pending { .. })
        ));
        profile_replies(&local, "synthetic-oauth-one", "synthetic-refresh-one");
        provider.credentials = credentials(
            run(
                &runtime,
                &plugin,
                region.channel,
                auth(&provider, AuthStep::Poll),
                local.scope(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(provider.credentials["region"], region.channel);
        assert_eq!(provider.credentials["uid"], "synthetic-user");
        assert_eq!(provider.credentials["access_token"], "synthetic-oauth-one");
        assert_eq!(provider.credentials["account_label"], "Synthetic User");
        assert_eq!(
            provider.credentials["organization_tags"],
            json!(["synthetic-tag"])
        );
        assert_eq!(provider.credentials["data_policy_agreed"], true);
        assert_eq!(provider.credentials["identity"]["uid"], "synthetic-user");
        assert!(
            provider.credentials["identity"]["encrypt_user_info"]
                .as_str()
                .is_some_and(|value| STANDARD.decode(value).is_ok())
        );
        {
            let requests = local.requests.lock();
            let poll = &requests[0];
            assert_eq!(
                url::Url::parse(&poll.url)
                    .unwrap()
                    .origin()
                    .ascii_serialization(),
                region.openapi
            );
            assert_eq!(
                url::Url::parse(&poll.url).unwrap().path(),
                "/api/v1/deviceToken/poll"
            );
            let poll_url = url::Url::parse(&poll.url).unwrap();
            let poll_query = poll_url.query_pairs().collect::<BTreeMap<_, _>>();
            assert_eq!(poll_query["nonce"], query["nonce"]);
            assert_eq!(
                URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(poll_query["verifier"].as_bytes())),
                query["challenge"]
            );
            let policy = requests.last().unwrap();
            verify_signed(
                policy,
                region.center,
                "/api/v2/config/getDataPolicy",
                "synthetic-user",
            );
            assert_eq!(
                header(policy, "Cosy-Data-Policy"),
                "disagree",
                "a policy lookup must not predeclare account consent"
            );
        }

        local.reply(Reply::json(json!({"device_token":"synthetic-oauth-two","refresh_token":"synthetic-refresh-two","expires_at":"2099-01-01T00:00:00Z","refresh_token_expires_at":"2099-02-01T00:00:00Z"})));
        local.reply(Reply::json(json!({
            "id":"synthetic-user", "uid":"secondary-profile-uid",
            "email":" synthetic@example.test ", "username":"synthetic-login",
            "nickname":"Synthetic Nickname", "name":"Synthetic User",
            "organization_id":"synthetic-org"
        })));
        local.reply(Reply::json(json!({"tags":["synthetic-tag"]})));
        local.reply(Reply::encoded(json!({"result":{"status":"AGREE"}})));
        provider.credentials = credentials(
            run(
                &runtime,
                &plugin,
                region.channel,
                auth(&provider, AuthStep::Refresh),
                local.scope(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(provider.credentials["access_token"], "synthetic-oauth-two");
        assert_eq!(
            provider.credentials["account_label"],
            "synthetic@example.test"
        );
        assert_eq!(
            provider.credentials["refresh_token"],
            "synthetic-refresh-two"
        );
        let refresh = local
            .requests
            .lock()
            .iter()
            .find(|request| request.url.ends_with("/api/v1/deviceToken/refresh"))
            .map(|request| serde_json::from_slice::<Value>(&request.body).unwrap())
            .unwrap();
        assert_eq!(refresh["refresh_token"], "synthetic-refresh-one");

        let before_rejected_refresh = local.requests.lock().len();
        local.reply(Reply::json(json!({"device_token":"synthetic-other-account-token","refresh_token":"synthetic-other-account-refresh"})));
        local.reply(Reply::json(
            json!({"id":"another-account","uid":"synthetic-user"}),
        ));
        let changed_account = run(
            &runtime,
            &plugin,
            region.channel,
            auth(&provider, AuthStep::Refresh),
            local.scope(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            changed_account,
            stravia_vendor_runtime::RuntimeError::Plugin {
                kind: ErrorKind::Auth,
                ..
            }
        ));
        assert_eq!(
            local.requests.lock().len(),
            before_rejected_refresh + 2,
            "a different canonical account must be rejected before tags or policy queries"
        );

        local.reply(Reply::encoded(catalog()));
        let discovered = run(
            &runtime,
            &plugin,
            region.channel,
            OperationInput::Discover {
                provider: provider.clone(),
                request: DiscoverRequest::default(),
            },
            local.scope(),
        )
        .await
        .unwrap();
        let OperationOutput::Discover(discovered) = discovered else {
            panic!("expected models")
        };
        assert_eq!(
            discovered
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["synthetic-model", "other-model"]
        );
        let model = &discovered.models[0];
        assert_eq!(model.display_name, "Synthetic Reasoning Vision");
        assert_eq!(model.metadata["reasoning"], true);
        assert_eq!(model.metadata["limit"]["input"], 32000);
        assert_eq!(model.metadata["limit"]["output"], 4096);
        assert_eq!(
            local.requests.lock().last().unwrap().url,
            format!("{}/algo/api/v2/model/list", region.infer)
        );
        verify_signed(
            local.requests.lock().last().unwrap(),
            region.infer,
            "/api/v2/model/list",
            "synthetic-user",
        );

        local.reply(Reply::json(json!({"user_id":"synthetic-user","user_type":"team_plus","user_quota":{"total":100,"used":25,"remaining":75,"unit":"credits"}})));
        let quota = run(
            &runtime,
            &plugin,
            region.channel,
            OperationInput::Allowance {
                provider: provider.clone(),
                request: AllowanceRequest::default(),
            },
            local.scope(),
        )
        .await
        .unwrap();
        let OperationOutput::Allowance(quota) = quota else {
            panic!("expected quota")
        };
        assert_eq!(quota.plan_label.as_deref(), Some("Team Plus"));
        assert_eq!(
            quota.account_label.as_deref(),
            Some("synthetic@example.test")
        );
        let allowance = quota
            .allowances
            .iter()
            .find(|row| {
                row.limit
                    .as_ref()
                    .is_some_and(|amount| amount.value == "100")
            })
            .expect("real user quota total");
        assert_eq!(allowance.used.as_ref().unwrap().value, "25");
        assert_eq!(allowance.remaining.as_ref().unwrap().value, "75");
        assert_eq!(allowance.limit.as_ref().unwrap().unit, "credits");
        {
            let requests = local.requests.lock();
            let quota_request = requests.last().unwrap();
            assert_eq!(
                quota_request.url,
                format!("{}/api/v2/quota/usage", region.openapi)
            );
            assert_eq!(
                header(quota_request, "Authorization"),
                "Bearer synthetic-oauth-two"
            );
        }
        // 升级前的凭据没有展示标签，额度仍可读取，不拿不透明 ID 或组织冒充账号。
        let mut legacy = provider.clone();
        legacy.credentials.remove("account_label");
        local.reply(Reply::json(json!({"user_id":"synthetic-user","user_type":"Qoder Pro","user_quota":{"used":9,"unit":"credits"}})));
        let partial = run(
            &runtime,
            &plugin,
            region.channel,
            OperationInput::Allowance {
                provider: legacy,
                request: AllowanceRequest::default(),
            },
            local.scope(),
        )
        .await
        .unwrap();
        let OperationOutput::Allowance(partial) = partial else {
            panic!("expected partial quota")
        };
        assert_eq!(partial.plan_label.as_deref(), Some("Qoder Pro"));
        assert!(partial.account_label.is_none());
        assert_eq!(partial.allowances[0].used.as_ref().unwrap().value, "9");
        assert!(
            partial.allowances[0].limit.is_none() && partial.allowances[0].remaining.is_none(),
            "missing total and remainder remain unknown, not zero"
        );
        local.reply(Reply::json(json!({})));
        assert!(
            run(
                &runtime,
                &plugin,
                region.channel,
                OperationInput::Allowance {
                    provider: provider.clone(),
                    request: AllowanceRequest::default()
                },
                local.scope()
            )
            .await
            .is_err(),
            "unknown quota must not become a fabricated zero balance"
        );

        let before = local.requests.lock().len();
        let mut crossed = provider.clone();
        crossed.credentials.insert(
            "region".into(),
            json!(if region.channel == "cn" {
                "global"
            } else {
                "cn"
            }),
        );
        assert!(
            run(
                &runtime,
                &plugin,
                region.channel,
                OperationInput::Discover {
                    provider: crossed,
                    request: DiscoverRequest::default()
                },
                local.scope()
            )
            .await
            .is_err()
        );
        assert_eq!(
            local.requests.lock().len(),
            before,
            "cross-region credentials must fail before outbound HTTP"
        );
        let revoked = run(
            &runtime,
            &plugin,
            region.channel,
            auth(&provider, AuthStep::Revoke),
            local.scope(),
        )
        .await
        .unwrap();
        assert!(matches!(
            revoked,
            OperationOutput::Auth(AuthResponse::Revoked)
        ));
        assert_eq!(
            local.requests.lock().len(),
            before,
            "local revoke must not invent an upstream API"
        );
        // Apply the SDK's Revoked response as the host does.
        provider.credentials.clear();
        assert!(
            run(
                &runtime,
                &plugin,
                region.channel,
                OperationInput::Discover {
                    provider: provider.clone(),
                    request: DiscoverRequest::default()
                },
                local.scope()
            )
            .await
            .is_err(),
            "a revoked account cannot make authenticated requests"
        );
        assert_eq!(local.requests.lock().len(), before);
        run(
            &runtime,
            &plugin,
            region.channel,
            auth(
                &provider,
                AuthStep::Start {
                    redirect_uri: String::new(),
                    state: "synthetic-expiring-state".into(),
                },
            ),
            local.scope(),
        )
        .await
        .unwrap();
        let mut expired: Value =
            serde_json::from_slice(local.state.lock().as_ref().unwrap()).unwrap();
        expired["device_login"]["deadline"] = json!(0);
        *local.state.lock() = Some(serde_json::to_vec(&expired).unwrap());
        assert!(
            run(
                &runtime,
                &plugin,
                region.channel,
                auth(&provider, AuthStep::Poll),
                local.scope()
            )
            .await
            .is_err(),
            "expired device flow must not poll upstream"
        );
        assert_eq!(local.requests.lock().len(), before);
        run(
            &runtime,
            &plugin,
            region.channel,
            auth(
                &provider,
                AuthStep::Start {
                    redirect_uri: String::new(),
                    state: "synthetic-denied-state".into(),
                },
            ),
            local.scope(),
        )
        .await
        .unwrap();
        local.reply(Reply::status(
            401,
            json!({"error":"synthetic-secret-oauth"}),
        ));
        let denied = run(
            &runtime,
            &plugin,
            region.channel,
            auth(&provider, AuthStep::Poll),
            local.scope(),
        )
        .await
        .unwrap_err();
        assert!(!format!("{denied:?}").contains("synthetic-secret-oauth"));
        assert!(local.replies.lock().is_empty());
        println!(
            "{}: native device login, PKCE, pending, profile, rotation, signed catalog, quota, isolation and revoke",
            region.channel
        );
    }
}

#[tokio::test]
#[ignore = "build the release wasm32-wasip2 component first"]
async fn official_cli_parallel_history_contract() {
    let runtime = VendorRuntime::new().unwrap();
    let plugin = runtime.load(&artifact()).await.unwrap();
    let endpoint = common::endpoint("anthropic").unwrap();
    // 来自官方 1.1.75 完整正常构造链的隔离合成执行，不调用插件构造器。
    let expected: Value = serde_json::from_str(include_str!(
        "fixtures/qoder_cli_1_1_75_parallel_tools.json"
    ))
    .unwrap();
    for region in REGIONS {
        let local = LocalUpstream::new(&plugin, &[region.infer, region.openapi, region.center]);
        let mut provider = snapshot(region);
        provider.model = Some("qfmodel".into());
        if region.channel == "cn" {
            provider
                .options
                .insert("machine_os".into(), json!("aarch64_linux"));
            provider
                .options
                .insert("machine_hostname".into(), json!("é.com/path"));
        }
        provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            id: Some("qfmodel".into()),
            family: None,
            selector: None,
            capabilities: Default::default(),
            extensions: BTreeMap::from([(
                "qoder_model_config".into(),
                json!({
                    "key":"qfmodel","display_name":"Synthetic Flash","source":"system",
                    "format":"openai","is_vl":true,"is_reasoning":false,
                    "max_input_tokens":200000,"max_output_tokens":16384,
                    "unknown_catalog_field":"must-not-reach-the-upstream"
                }),
            )]),
        });
        run(
            &runtime,
            &plugin,
            region.channel,
            auth(
                &provider,
                AuthStep::Start {
                    redirect_uri: String::new(),
                    state: "synthetic-official-state".into(),
                },
            ),
            local.scope(),
        )
        .await
        .unwrap();
        profile_replies(
            &local,
            "synthetic-official-token",
            "synthetic-official-refresh",
        );
        provider.credentials = credentials(
            run(
                &runtime,
                &plugin,
                region.channel,
                auth(&provider, AuthStep::Poll),
                local.scope(),
            )
            .await
            .unwrap(),
        );
        let mut input = ProtocolTransform::global().bind(endpoint, endpoint).unwrap().decode_request(json!({
            "model":"client-route","stream":true,"max_tokens":16384,"system":"synthetic system",
            "messages":[
                {"role":"user","content":"synthetic question"},
                {"role":"assistant","content":[
                    {"type":"tool_use","id":"call_a","name":"echo","input":{"value":"alpha"}},
                    {"type":"tool_use","id":"call_b","name":"echo","input":{"value":"beta"}}
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","content":"beta","tool_use_id":"call_b"},
                    {"type":"tool_result","content":"alpha","tool_use_id":"call_a","is_error":true},
                    {"type":"text","text":"synthetic continuation"}
                ]}
            ],
            "tools":[{"name":"echo","description":"Synthetic echo","input_schema":{"type":"object","properties":{"value":{"type":"string"}}}}]
        })).unwrap();
        input.reasoning.level = Some(stravia_runtime_contract::thinking::ThinkingLevel::Medium);
        // VendorRuntime 接收 canonical IR；入口 codec 已摊平结果，不能用丢失错误标记的 wire 解码器验证此契约。
        use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent, Role};
        input.items.retain(|item| item.role != Role::Tool);
        input.items.last_mut().unwrap().content = MessageContent::Blocks(vec![
            ContentBlock::ToolResult {
                tool_use_id: "call_b".into(),
                content: json!("beta"),
                content_kind: None,
                is_error: None,
                cache_control: None,
            },
            ContentBlock::ToolResult {
                tool_use_id: "call_a".into(),
                content: json!("alpha"),
                content_kind: None,
                is_error: Some(true),
                cache_control: None,
            },
            ContentBlock::Text {
                text: Arc::new("synthetic continuation".into()),
                cache_control: None,
            },
        ]);
        let completed = envelope(
            json!({"id":"synthetic-official-response","model":"qfmodel","choices":[{"index":0,"delta":{"content":"accepted"},"finish_reason":"stop"}]}),
        ) + "event: finish\ndata: {}\n\n";
        local.reply(Reply::stream(&completed, 7));
        let started_at = chrono::Utc::now().timestamp_millis();
        let result = run(
            &runtime,
            &plugin,
            region.channel,
            OperationInput::Infer {
                provider: provider.clone(),
                request: input,
            },
            local.scope(),
        )
        .await
        .unwrap();
        assert_eq!(
            response_wire(result)["choices"][0]["message"]["content"],
            "accepted"
        );
        let requests = local.requests.lock();
        let request = requests.last().unwrap();
        // Official CN/global standalone 1.2.6, Bun 1.4.4 main request.
        // Optional tracing, model and identity fields depend on operation context.
        let captured_names = [
            "Accept",
            "Authorization",
            "Cache-Control",
            "Connection",
            "Content-Type",
            "Cosy-Business-Product",
            "Cosy-Business-Type",
            "Cosy-ClientType",
            "Cosy-Data-Policy",
            "Cosy-Date",
            "Cosy-Key",
            "Cosy-MachineId",
            "Cosy-MachineOS",
            "Cosy-MachineToken",
            "Cosy-MachineType",
            "Cosy-Scene",
            "Cosy-User",
            "Cosy-Version",
            "Login-Version",
            "User-Agent",
            "Host",
            "Accept-Encoding",
            "Content-Length",
        ];
        let actual_names: Vec<_> = request
            .headers
            .iter()
            .map(|field| field.name.as_str())
            .filter(|name| {
                !matches!(
                    *name,
                    "traceparent"
                        | "X-Model-Key"
                        | "X-Model-Source"
                        | "X-Qoder-Region"
                        | "Cosy-MachineHostname"
                        | "Cosy-Organization-Id"
                        | "Cosy-Organization-Tags"
                )
            })
            .collect();
        assert_eq!(
            actual_names, captured_names,
            "inference field spelling and order"
        );
        assert_eq!(
            request.headers.get("User-Agent"),
            Some(b"Bun/1.4.4".as_slice())
        );
        assert_eq!(header(request, "Cosy-Version"), "1.2.6");
        assert_eq!(
            request.headers.get("X-Qoder-Region"),
            (region.channel == "global").then_some(b"2".as_slice())
        );
        assert_eq!(
            header(request, "Cosy-MachineToken"),
            provider.credentials["machine_id"].as_str().unwrap()
        );
        assert_eq!(header(request, "Cosy-MachineType"), "5");
        assert!(request.headers.get("Cosy-MachineCode").is_none());
        for name in ["host", "content-length"] {
            assert_eq!(
                request.headers.get(name),
                Some(b"".as_slice()),
                "{name} must be an empty host-generated slot"
            );
        }
        assert_eq!(
            request.headers.get("connection"),
            Some(b"keep-alive".as_slice())
        );
        let actual = verify_signed(
            request,
            region.infer,
            "/api/v2/service/pro/sse/agent_chat_generation",
            "synthetic-user",
        )
        .unwrap();
        let mut oracle = expected.clone();
        let business = &actual["business"];
        assert!(
            business["begin_at"].as_i64().is_some_and(
                |value| value >= started_at && value <= chrono::Utc::now().timestamp_millis()
            ),
            "the business start must belong to this inference operation"
        );
        let business_id = uuid::Uuid::parse_str(business["id"].as_str().unwrap()).unwrap();
        assert_eq!(business_id.get_version_num(), 4);
        assert_ne!(business["id"], actual["request_id"]);
        assert_eq!(business["id"], actual["request_set_id"]);
        // The interactive 1.1.75 PTY request carries the selected model key;
        // the older isolated-function fixture did not construct that lifecycle.
        assert_eq!(business["model_key"], "qfmodel");
        oracle["business"]["model_key"] = json!("qfmodel");
        // 保留旧合成样本的反序和错误结果；1.2.6 的用户正文为块数组，调用无 index。
        for i in [1, 5] {
            let user = &mut oracle["messages"][i];
            user["content"] = user.as_object_mut().unwrap().remove("contents").unwrap();
        }
        for call in oracle["messages"][2]["tool_calls"].as_array_mut().unwrap() {
            call.as_object_mut().unwrap().remove("index");
        }
        oracle["parameters"]["context_length"] = json!(200000);
        oracle["business"]["version"] = json!("1.2.6");
        oracle["business"]["id"] = business["id"].clone();
        oracle["business"]["begin_at"] = business["begin_at"].clone();
        oracle["session_id"] = json!(NATIVE_SESSION_ID);
        for key in ["request_id", "request_set_id", "chat_record_id"] {
            oracle[key] = actual[key].clone();
        }
        oracle["session_type"] = json!(if region.channel == "cn" {
            "qoderclicn"
        } else {
            "qodercli"
        });
        assert_eq!(
            actual, oracle,
            "parallel calls and reversed/error tool results must match the official CLI"
        );
        assert_eq!(
            header(request, "Cosy-MachineOS"),
            if region.channel == "cn" {
                "aarch64_linux"
            } else {
                "x86_64_win32"
            }
        );
        if region.channel == "cn" {
            assert_eq!(header(request, "Cosy-MachineHostname"), "xn--9ca.com");
        }
        let policy = requests
            .iter()
            .find(|request| request.url.contains("/api/v2/config/getDataPolicy?"))
            .unwrap();
        assert_eq!(
            header(policy, "Cosy-MachineOS"),
            header(request, "Cosy-MachineOS")
        );
        assert!(
            !policy
                .headers
                .iter()
                .any(|field| field.name.eq_ignore_ascii_case("Cosy-MachineHostname")),
            "machine hostname belongs only to the inference transport"
        );
        println!(
            "{}: official CLI body oracle and native client identity headers accepted",
            region.channel
        );
    }
}

#[tokio::test]
#[ignore = "build the release wasm32-wasip2 component first"]
async fn official_cli_ignores_non_cli_request_fields_contract() {
    let runtime = VendorRuntime::new().unwrap();
    let plugin = runtime.load(&artifact()).await.unwrap();
    let schema = json!({
        "type":"object",
        "properties":{
            "seed":{"type":"integer"},
            "strict":{"type":"boolean"},
            "cache_control":{"type":"string"},
            "meta":{"type":"object"},
            "response_format":{"type":"string"},
            "parallel_tool_calls":{"type":"boolean"}
        },
        "required":["seed","strict"]
    });
    for region in REGIONS {
        let local = LocalUpstream::new(&plugin, &[region.infer, region.openapi, region.center]);
        let mut provider = snapshot(region);
        run(
            &runtime,
            &plugin,
            region.channel,
            auth(
                &provider,
                AuthStep::Start {
                    redirect_uri: String::new(),
                    state: "synthetic-whitelist-state".into(),
                },
            ),
            local.scope(),
        )
        .await
        .unwrap();
        profile_replies(
            &local,
            "synthetic-whitelist-token",
            "synthetic-whitelist-refresh",
        );
        provider.credentials = credentials(
            run(
                &runtime,
                &plugin,
                region.channel,
                auth(&provider, AuthStep::Poll),
                local.scope(),
            )
            .await
            .unwrap(),
        );
        provider.client_headers = [
            "authorization",
            "COSY-KEY",
            "Cosy-Date",
            "Cosy-User",
            "Cosy-MachineId",
            "Cosy-MachineOS",
            "Cosy-MachineHostname",
            "Cosy-MachineToken",
            "Cosy-MachineType",
            "Cosy-MachineCode",
            "Cosy-Organization-Id",
            "Cosy-Organization-Tags",
            "Cosy-Data-Policy",
            "Cosy-Version",
            "Cosy-ClientType",
            "Cosy-Business-Product",
            "Cosy-Business-Type",
            "Cosy-Scene",
            "X-Model-Key",
            "X-Custom",
        ]
        .into_iter()
        .map(|name| (name.into(), "malicious-client-override".into()))
        .collect();
        let mut input = request();
        // 直接设置 canonical IR 的已知字段，避免入口 codec 丢弃扩展造成伪覆盖。
        input.generation.temperature = Some(0.25);
        input.generation.top_p = Some(0.75);
        input.generation.max_tokens = Some(1234);
        input.generation.seed = Some(42);
        input.generation.stop = Some(vec!["ignored-stop".into()]);
        input.generation.presence_penalty = Some(0.5);
        input.generation.frequency_penalty = Some(-0.5);
        input.response_format =
            Some(serde_json::from_value(json!({"type":"json_object"})).unwrap());
        input.parallel_tool_calls = Some(false);
        input.items[0].content =
            stravia_runtime_contract::protocol::ir::MessageContent::Blocks(vec![
                stravia_runtime_contract::protocol::ir::ContentBlock::Text {
                    text: Arc::new("你好".into()),
                    cache_control: Some(
                        serde_json::from_value(
                            json!({"ttl":"ephemeral1h","breakpoint_priority":1}),
                        )
                        .unwrap(),
                    ),
                },
            ]);
        let tool = &mut input.tools.as_mut().unwrap()[0];
        tool.parameters = schema.clone();
        tool.strict = Some(true);
        let completed = envelope(json!({
            "id":"synthetic-whitelist-response","model":"synthetic-model",
            "choices":[{"index":0,"delta":{"content":"accepted"},"finish_reason":"stop"}]
        })) + &envelope(json!({
            "id":"synthetic-whitelist-response","model":"synthetic-model","choices":[],
            "usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}
        })) + "event: finish\ndata: {}\n\n";
        local.reply(Reply::stream(&completed, 7));
        let wire = response_wire(
            run(
                &runtime,
                &plugin,
                region.channel,
                OperationInput::Infer {
                    provider: provider.clone(),
                    request: input,
                },
                local.scope(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(wire["choices"][0]["message"]["content"], "accepted");
        assert_eq!(wire["choices"][0]["finish_reason"], "stop");
        assert_eq!(wire["usage"]["prompt_tokens"], 11);
        assert_eq!(wire["usage"]["completion_tokens"], 7);
        assert_eq!(wire["usage"]["total_tokens"], 18);
        let requests = local.requests.lock();
        let outbound = requests.last().unwrap();
        let body = verify_signed(
            outbound,
            region.infer,
            "/api/v2/service/pro/sse/agent_chat_generation",
            "synthetic-user",
        )
        .unwrap();
        assert_eq!(
            body["parameters"],
            json!({"temperature":0.25,"top_p":0.75,"max_tokens":1234}),
            "only CLI generation options may reach the transport"
        );
        for field in [
            "seed",
            "stop",
            "presence_penalty",
            "frequency_penalty",
            "response_format",
            "parallel_tool_calls",
            "disable_parallel_tool_calls",
        ] {
            assert!(body.get(field).is_none(), "unexpected top-level {field}");
        }
        let outbound_tool = &body["tools"][0];
        assert_eq!(outbound_tool["function"]["name"], "weather");
        assert_eq!(
            outbound_tool["function"]["parameters"], schema,
            "schema properties are user data, not transport options"
        );
        for field in ["strict", "cache_control", "meta"] {
            assert!(
                outbound_tool.get(field).is_none(),
                "unexpected tool {field}"
            );
            assert!(
                outbound_tool["function"].get(field).is_none(),
                "unexpected function {field}"
            );
        }
        assert!(body["messages"][0].get("contents").is_none());
        assert_eq!(
            body["messages"][0]["content"],
            json!([{"type":"text","text":"你好","cache_control":{"type":"ephemeral"}}]),
            "canonical cache settings must use the CLI shape, without TTL or priority fields"
        );
        assert_eq!(header(outbound, "X-Model-Key"), "synthetic-model");
        assert_eq!(
            header(outbound, "Cosy-MachineId"),
            provider.credentials["machine_id"].as_str().unwrap()
        );
        assert_eq!(
            header(outbound, "Cosy-MachineToken"),
            provider.credentials["machine_id"].as_str().unwrap()
        );
        assert_eq!(header(outbound, "Cosy-MachineType"), "5");
        assert!(outbound.headers.get("Cosy-MachineCode").is_none());
        assert_eq!(header(outbound, "Cosy-Organization-Id"), "synthetic-org");
        assert_eq!(header(outbound, "Cosy-Organization-Tags"), "synthetic-tag");
        assert_eq!(header(outbound, "Cosy-Data-Policy"), "agree");
        assert!(
            outbound.headers.iter().all(|field| {
                !field.name.eq_ignore_ascii_case("X-Custom")
                    && field.bytes.as_slice() != b"malicious-client-override"
            }),
            "client headers must neither pass through nor override native signing and identity"
        );
        for (name, _) in &provider.client_headers {
            assert!(
                outbound
                    .headers
                    .iter()
                    .filter(|field| field.name.eq_ignore_ascii_case(name))
                    .count()
                    <= 1,
                "client header {name} must not append a competing native header"
            );
        }
    }
}

#[tokio::test]
#[ignore = "build the release wasm32-wasip2 component first"]
async fn official_cli_cache_boundaries_and_chain_identity_contract() {
    use stravia_runtime_contract::protocol::ir::response::mark_response_history;
    use stravia_runtime_contract::protocol::ir::{ContentBlock, MessageContent, Role};
    let runtime = VendorRuntime::new().unwrap();
    let plugin = runtime.load(&artifact()).await.unwrap();
    let region = REGIONS[0];
    let local = LocalUpstream::new(&plugin, &[region.infer, region.openapi, region.center]);
    let mut provider = snapshot(region);
    provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
        id: Some("synthetic-model".into()),
        family: None,
        selector: None,
        capabilities: Default::default(),
        extensions: BTreeMap::from([(
            "qoder_model_config".into(),
            json!({"is_vl":true,"source":"system"}),
        )]),
    });
    run(
        &runtime,
        &plugin,
        region.channel,
        auth(
            &provider,
            AuthStep::Start {
                redirect_uri: String::new(),
                state: "synthetic-cache-state".into(),
            },
        ),
        local.scope(),
    )
    .await
    .unwrap();
    profile_replies(&local, "synthetic-cache-token", "synthetic-cache-refresh");
    provider.credentials = credentials(
        run(
            &runtime,
            &plugin,
            region.channel,
            auth(&provider, AuthStep::Poll),
            local.scope(),
        )
        .await
        .unwrap(),
    );
    let text = |value: &str| ContentBlock::Text {
        text: Arc::new(value.into()),
        cache_control: None,
    };
    let tool_use = || ContentBlock::ToolUse {
        id: "call_boundary".into(),
        name: "weather".into(),
        input: json!({"city":"杭州"}),
        cache_control: None,
    };
    let mut assistant = request().items.remove(0);
    assistant.role = Role::Assistant;
    assistant.content = MessageContent::Blocks(vec![text("prior"), tool_use()]);
    let mut excluded = request();
    let mut result = excluded.items.remove(0);
    result.content = MessageContent::Blocks(vec![ContentBlock::ToolResult {
        tool_use_id: "call_boundary".into(),
        content: json!("result"),
        content_kind: None,
        is_error: None,
        cache_control: None,
    }]);
    excluded.items = vec![assistant.clone(), result];
    let mut assistant_tail = request();
    assistant_tail.items.push(assistant);
    let mut image_tail = request();
    image_tail.items[0].content = MessageContent::Blocks(vec![
        text("before image"),
        ContentBlock::Image {
            source: stravia_runtime_contract::protocol::ir::MediaSource::Url(
                "https://example.invalid/image.png".into(),
            ),
            detail: None,
            cache_control: None,
        },
    ]);
    let mut empty_tail = request();
    empty_tail.items[0].content = MessageContent::Blocks(vec![text("before empty"), text("")]);
    let mut response_boundaries = request();
    response_boundaries.items = serde_json::from_value(json!([
        {"role":"assistant","content":"first "},
        {"role":"assistant","content":"response"},
        {"role":"assistant","content":"second response"},
        {"role":"assistant","content":"client message"},
        {"role":"user","content":"continue"}
    ]))
    .unwrap();
    mark_response_history(&mut response_boundaries.items[..2], "synthetic-response-1");
    mark_response_history(&mut response_boundaries.items[2..3], "synthetic-response-2");
    let expected_call = json!([{
        "id":"call_boundary","type":"function",
        "function":{"name":"weather","arguments":"{\"city\":\"杭州\"}"}
    }]);
    let cases = [
        (
            "tool-only tail does not mark previous messages",
            excluded,
            json!([
                {"role":"assistant","content":"prior","tool_calls":expected_call},
                {"role":"tool","tool_call_id":"call_boundary","content":"result","cache_control":{"type":"ephemeral"}}
            ]),
        ),
        (
            "assistant text before excluded tool use is marked",
            assistant_tail,
            json!([
                {"role":"user","content":[{"type":"text","text":"你好"}]},
                {"role":"assistant","content":"prior","cache_control":{"type":"ephemeral"},"tool_calls":expected_call}
            ]),
        ),
        (
            "image breakpoint is retained without marking earlier text",
            image_tail,
            json!([{
                "role":"user",
                "content":[{"type":"text","text":"before image"},{"type":"image_url","image_url":{"url":"https://example.invalid/image.png"},"cache_control":{"type":"ephemeral"}}],
                "contents":[{"type":"text","text":"before image"},{"type":"image_url","image_url":{"url":"https://example.invalid/image.png"},"cache_control":{"type":"ephemeral"}}]
            }]),
        ),
        (
            "empty breakpoint is omitted without marking earlier text",
            empty_tail,
            json!([{"role":"user","content":[{"type":"text","text":"before empty"}]}]),
        ),
        (
            "response boundaries separate turns without splitting one response",
            response_boundaries,
            json!([
                {"role":"assistant","content":"first response"},
                {"role":"assistant","content":"second response"},
                {"role":"assistant","content":"client message"},
                {"role":"user","content":[{"type":"text","text":"continue","cache_control":{"type":"ephemeral"}}]}
            ]),
        ),
        (
            "normal user text is normalized before automatic cache selection",
            request(),
            json!([{"role":"user","content":[{"type":"text","text":"你好","cache_control":{"type":"ephemeral"}}]}]),
        ),
    ];
    let mut previous_ids: Option<(Value, Value)> = None;
    let last_case = cases.len() - 1;
    for (index, (label, mut input, expected)) in cases.into_iter().enumerate() {
        input.meta.vendor.ingress.insert(
            "__stravia_generation_session_id".into(),
            json!("client-controlled-session"),
        );
        input.meta.vendor.ingress.insert(
            "source_session_id".into(),
            json!("client-controlled-source"),
        );
        let expected_session = if index == last_case {
            provider.operation_metadata.insert(
                "client_conversation_id".into(),
                json!("fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"),
            );
            "9fb8b35c-8899-4520-90ae-97a7ffd9ccf4"
        } else {
            NATIVE_SESSION_ID
        };
        let completed = envelope(json!({
            "id":"synthetic-boundary-response","model":"synthetic-model",
            "choices":[{"index":0,"delta":{"content":"accepted"},"finish_reason":"stop"}]
        })) + "event: finish\ndata: {}\n\n";
        local.reply(Reply::stream(&completed, 7));
        let wire = response_wire(
            run(
                &runtime,
                &plugin,
                region.channel,
                OperationInput::Infer {
                    provider: provider.clone(),
                    request: input,
                },
                local.scope(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(wire["choices"][0]["message"]["content"], "accepted");
        let requests = local.requests.lock();
        let body = verify_signed(
            requests.last().unwrap(),
            region.infer,
            "/api/v2/service/pro/sse/agent_chat_generation",
            "synthetic-user",
        )
        .unwrap();
        assert_eq!(body["messages"], expected, "{label}");
        assert_eq!(body["session_id"], expected_session, "{label}");
        assert_eq!(body["request_id"], body["chat_record_id"]);
        assert_ne!(body["request_id"], body["request_set_id"]);
        assert_eq!(body["request_set_id"], body["business"]["id"], "{label}");
        if let Some((request_id, request_set_id)) = &previous_ids {
            assert_ne!(&body["request_id"], request_id);
            assert_ne!(&body["request_set_id"], request_set_id);
        }
        previous_ids = Some((body["request_id"].clone(), body["request_set_id"].clone()));
        for key in [
            "source_session_id",
            "prompt_cache_key",
            "prompt_cache_retention",
            "previous_response_id",
        ] {
            assert!(body.get(key).is_none(), "{label}: unexpected {key}");
            assert!(
                body["parameters"].get(key).is_none(),
                "{label}: unexpected {key}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "build the release wasm32-wasip2 component first"]
async fn responses_items_preserve_native_assistant_turns() {
    let runtime = VendorRuntime::new().unwrap();
    let plugin = runtime.load(&artifact()).await.unwrap();
    let endpoint = common::endpoint("open-responses").unwrap();
    // 官方 1.2.6 实际回传的并行 Read 与推理块，路径已脱敏。
    let expected: Value = serde_json::from_str(include_str!(
        "fixtures/qoder_cli_1_2_6_reasoning_tools.json"
    ))
    .unwrap();
    for region in REGIONS {
        let local = LocalUpstream::new(&plugin, &[region.infer, region.openapi, region.center]);
        let mut provider = snapshot(region);
        run(
            &runtime,
            &plugin,
            region.channel,
            auth(
                &provider,
                AuthStep::Start {
                    redirect_uri: String::new(),
                    state: "synthetic-turn-state".into(),
                },
            ),
            local.scope(),
        )
        .await
        .unwrap();
        profile_replies(&local, "synthetic-turn-token", "synthetic-turn-refresh");
        provider.credentials = credentials(
            run(
                &runtime,
                &plugin,
                region.channel,
                auth(&provider, AuthStep::Poll),
                local.scope(),
            )
            .await
            .unwrap(),
        );
        let input = ProtocolTransform::global()
            .bind(endpoint, endpoint)
            .unwrap()
            .decode_request(json!({
                "model":"client-route","stream":true,
                "input":[
                    {"role":"user","content":"Read both files."},
                    {"type":"reasoning","summary":[{"type":"summary_text","text":"Need both files."}]},
                    {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Checking."}]},
                    {"type":"function_call","call_id":"call_a","name":"Read","arguments":"{\"file_path\":\"<workspace>/a.txt\"}"},
                    {"type":"function_call","call_id":"call_b","name":"Read","arguments":"{\"file_path\":\"<workspace>/b.txt\"}"},
                    {"type":"function_call_output","call_id":"call_b","output":"beta"},
                    {"type":"function_call_output","call_id":"call_a","output":"alpha"},
                    {"role":"user","content":"Continue."},
                    {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Next turn."}]}
                ]
            }))
            .unwrap();
        let completed = envelope(json!({
            "choices":[{"index":0,"delta":{"content":"alpha/beta"},"finish_reason":"stop"}]
        })) + "event: finish\ndata: {}\n\n";
        local.reply(Reply::stream(&completed, 7));
        run(
            &runtime,
            &plugin,
            region.channel,
            OperationInput::Infer {
                provider,
                request: input,
            },
            local.scope(),
        )
        .await
        .unwrap();
        let requests = local.requests.lock();
        let body = verify_signed(
            requests.last().unwrap(),
            region.infer,
            "/api/v2/service/pro/sse/agent_chat_generation",
            "synthetic-user",
        )
        .unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages
                .iter()
                .map(|row| row["role"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["user", "assistant", "tool", "tool", "user", "assistant"],
            "canonical item boundaries must not split a native assistant turn"
        );
        assert_eq!(messages[1], expected);
        assert_eq!(messages[2]["tool_call_id"], "call_b");
        assert_eq!(messages[3]["tool_call_id"], "call_a");
        assert_eq!(messages[5]["content"], "Next turn.");
    }
}

#[tokio::test]
#[ignore = "build the release wasm32-wasip2 component first"]
async fn native_enveloped_stream_completion_and_failure_contract() {
    let runtime = VendorRuntime::new().unwrap();
    let plugin = runtime.load(&artifact()).await.unwrap();
    for region in REGIONS {
        let local = LocalUpstream::new(&plugin, &[region.infer, region.openapi, region.center]);
        let mut provider = snapshot(region);
        run(
            &runtime,
            &plugin,
            region.channel,
            auth(
                &provider,
                AuthStep::Start {
                    redirect_uri: String::new(),
                    state: "synthetic-stream-state".into(),
                },
            ),
            local.scope(),
        )
        .await
        .unwrap();
        profile_replies(&local, "synthetic-secret-oauth", "synthetic-secret-refresh");
        provider.credentials = credentials(
            run(
                &runtime,
                &plugin,
                region.channel,
                auth(&provider, AuthStep::Poll),
                local.scope(),
            )
            .await
            .unwrap(),
        );
        local.reply(Reply::encoded(catalog()));
        let discovered = run(
            &runtime,
            &plugin,
            region.channel,
            OperationInput::Discover {
                provider: provider.clone(),
                request: DiscoverRequest::default(),
            },
            local.scope(),
        )
        .await
        .unwrap();
        let OperationOutput::Discover(discovered) = discovered else {
            panic!("expected models")
        };
        assert_eq!(
            discovered
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["synthetic-model", "other-model"],
            "disabled and BYOK-only entries must not be advertised as usable native models"
        );
        let model = discovered
            .models
            .iter()
            .find(|model| model.id == "synthetic-model")
            .unwrap();
        provider.model_metadata = Some(stravia_vendor_sdk::ModelMetadata {
            id: Some(model.id.clone()),
            family: model.family.clone(),
            selector: model.selector.clone(),
            capabilities: model.capabilities.clone(),
            extensions: model.metadata.clone(),
        });
        for chunk_size in [1, 7] {
            local.events.lock().clear();
            local.reply(Reply::stream(&stream(true), chunk_size));
            let mut input = request();
            input.reasoning.level = Some(stravia_protocol_contract::thinking::ThinkingLevel::High);
            input.items[0].content =
                stravia_runtime_contract::protocol::ir::MessageContent::Blocks(vec![
                    stravia_runtime_contract::protocol::ir::ContentBlock::Text {
                        text: Arc::new("你好".into()),
                        cache_control: None,
                    },
                ]);
            let wire = response_wire(
                run(
                    &runtime,
                    &plugin,
                    region.channel,
                    OperationInput::Infer {
                        provider: provider.clone(),
                        request: input,
                    },
                    local.scope(),
                )
                .await
                .unwrap(),
            );
            assert_eq!(wire["choices"][0]["message"]["content"], "你好");
            assert_eq!(wire["choices"][0]["message"]["reasoning_content"], "想");
            assert_eq!(
                wire["choices"][0]["message"]["tool_calls"][0]["id"],
                "call_weather"
            );
            assert_eq!(
                wire["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
                "weather"
            );
            assert_eq!(
                wire["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
                "{\"city\":\"杭州\"}"
            );
            assert_eq!(wire["choices"][0]["finish_reason"], "tool_calls");
            assert_eq!(wire["usage"]["prompt_tokens"], 11);
            assert_eq!(wire["usage"]["completion_tokens"], 7);
            assert_eq!(wire["usage"]["total_tokens"], 18);
            assert_eq!(
                local
                    .events
                    .lock()
                    .iter()
                    .filter(|event| matches!(event, RuntimeEvent::Completed))
                    .count(),
                1
            );
            let requests = local.requests.lock();
            let body = verify_signed(
                requests.last().unwrap(),
                region.infer,
                "/api/v2/service/pro/sse/agent_chat_generation",
                "synthetic-user",
            )
            .unwrap();
            assert_eq!(body["model_config"]["key"], "synthetic-model");
            assert!(body["parameters"].get("reasoning_effort").is_none());
            assert!(body["parameters"].get("enable_thinking").is_none());
            assert_eq!(body["session_id"], NATIVE_SESSION_ID);
            assert_eq!(body["request_id"], body["chat_record_id"]);
            assert_ne!(
                body["request_set_id"], body["request_id"],
                "the normal CLI lifecycle supplies a distinct request-set ID"
            );
            for key in ["request_id", "request_set_id", "session_id"] {
                assert_eq!(
                    uuid::Uuid::parse_str(body[key].as_str().unwrap())
                        .unwrap()
                        .get_version_num(),
                    4,
                    "{key} must use the native UUID layout"
                );
            }
            let user = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|message| message["role"] == "user")
                .unwrap();
            assert_eq!(user["content"][0]["text"], "你好");
            assert_eq!(
                user["content"][0]["cache_control"],
                json!({"type":"ephemeral"}),
                "the CLI marks the last eligible block even without an explicit input cache hint"
            );
            assert_eq!(body["tools"][0]["function"]["name"], "weather");
        }
        // A valid inner finish_reason and inner [DONE] are not authoritative completion.
        local.events.lock().clear();
        local.reply(Reply::stream(&stream(false), 3));
        assert!(
            run(
                &runtime,
                &plugin,
                region.channel,
                OperationInput::Infer {
                    provider: provider.clone(),
                    request: request()
                },
                local.scope()
            )
            .await
            .is_err()
        );
        assert!(
            !local
                .events
                .lock()
                .iter()
                .any(|event| matches!(event, RuntimeEvent::Completed))
        );
        // Cover both a failed outer status and a business error inside an HTTP-200 envelope.
        for status in [401, 200] {
            local.events.lock().clear();
            let error_body = format!(
                "data: {}\n\nevent: finish\ndata: {{}}\n\n",
                json!({"headers":{},"body":json!({"error":{"message":"synthetic-secret-oauth synthetic-secret-refresh","code":"unauthorized"}}).to_string(),"statusCodeValue":status,"statusCode":if status == 200 { "OK" } else { "UNAUTHORIZED" }})
            );
            local.reply(Reply::stream(&error_body, 2));
            let error = run(
                &runtime,
                &plugin,
                region.channel,
                OperationInput::Infer {
                    provider: provider.clone(),
                    request: request(),
                },
                local.scope(),
            )
            .await
            .unwrap_err();
            let diagnostic = format!(
                "{error:?} {}",
                error.diagnostic_message().unwrap_or_default()
            );
            assert!(!diagnostic.contains("synthetic-secret-oauth"));
            assert!(!diagnostic.contains("synthetic-secret-refresh"));
            assert!(
                !local
                    .events
                    .lock()
                    .iter()
                    .any(|event| matches!(event, RuntimeEvent::Completed)),
                "in-band error cannot be completed successfully by a later finish event"
            );
        }
        for code in [105, 10605, 103] {
            local.events.lock().clear();
            let business_error = format!(
                "data: {}\n\nevent: finish\ndata: {{}}\n\n",
                json!({"headers":{},"body":json!({"code":code.to_string(),"retryAfterMs":1500,"message":"synthetic-secret-oauth"}).to_string(),"statusCodeValue":500,"statusCode":"ERROR"})
            );
            local.reply(Reply::stream(&business_error, 2));
            let error = run(
                &runtime,
                &plugin,
                region.channel,
                OperationInput::Infer {
                    provider: provider.clone(),
                    request: request(),
                },
                local.scope(),
            )
            .await
            .unwrap_err();
            match code {
                105 => assert_eq!(
                    error.model_error_kind(),
                    Some(AiErrorKind::AuthenticationError)
                ),
                10605 => {
                    assert_eq!(error.model_error_kind(), Some(AiErrorKind::RateLimitError));
                    assert_eq!(error.retry_after(), Some(Duration::from_millis(1500)));
                }
                103 => {
                    assert_eq!(error.model_error_kind(), Some(AiErrorKind::InvalidRequest));
                    assert!(
                        error.retry_after().is_none(),
                        "duplicate request is not a retryable queue response"
                    );
                }
                _ => unreachable!(),
            }
            assert!(
                !error
                    .diagnostic_message()
                    .unwrap_or_default()
                    .contains("synthetic-secret-oauth")
            );
            assert!(
                !local
                    .events
                    .lock()
                    .iter()
                    .any(|event| matches!(event, RuntimeEvent::Completed))
            );
        }
        assert!(local.replies.lock().is_empty());
        println!(
            "{}: independent request decoding/signature verification; byte-fragmented Chinese/reasoning/tools/usage; finish authority; truncated and in-band failure",
            region.channel
        );
    }
}

#[tokio::test]
#[ignore = "build the release wasm32-wasip2 component first"]
async fn oauth_refresh_recovery_contract() {
    let region = REGIONS[0];
    let runtime = VendorRuntime::new().unwrap();
    let plugin = runtime.load(&artifact()).await.unwrap();
    let local = LocalUpstream::new(&plugin, &[region.infer, region.openapi, region.center]);
    let mut provider = snapshot(region);
    run(
        &runtime,
        &plugin,
        region.channel,
        auth(
            &provider,
            AuthStep::Start {
                redirect_uri: String::new(),
                state: "synthetic-refresh-recovery".into(),
            },
        ),
        local.scope(),
    )
    .await
    .unwrap();
    profile_replies(&local, "synthetic-access", "synthetic-refresh");
    provider.credentials = credentials(
        run(
            &runtime,
            &plugin,
            region.channel,
            auth(&provider, AuthStep::Poll),
            local.scope(),
        )
        .await
        .unwrap(),
    );
    for (status, payload, kind) in [
        (
            400,
            json!({"error":"invalid_grant"}),
            AiErrorKind::AuthenticationError,
        ),
        (
            403,
            json!({"error":"insufficient_permissions"}),
            AiErrorKind::AuthorizationError,
        ),
        (
            429,
            json!({"error":"invalid_grant"}),
            AiErrorKind::RateLimitError,
        ),
        (
            503,
            json!({"error":"invalid_grant"}),
            AiErrorKind::ServiceUnavailable,
        ),
        (200, json!({}), AiErrorKind::Unknown),
    ] {
        local.reply(Reply::status(status, payload));
        let error = run(
            &runtime,
            &plugin,
            region.channel,
            auth(&provider, AuthStep::Refresh),
            local.scope(),
        )
        .await
        .unwrap_err();
        if kind == AiErrorKind::AuthenticationError {
            assert!(
                matches!(
                    error,
                    RuntimeError::Plugin {
                        kind: ErrorKind::Auth,
                        ..
                    }
                ),
                "refresh HTTP {status}: {error:?}"
            );
        } else if kind == AiErrorKind::Unknown {
            assert!(
                matches!(
                    error,
                    RuntimeError::Plugin {
                        kind: ErrorKind::Upstream(_),
                        ..
                    }
                ),
                "malformed response is not revoked authorization: {error:?}"
            );
        } else {
            assert_eq!(
                error.model_error_kind(),
                Some(kind),
                "refresh HTTP {status}"
            );
        }
    }
    let access_expiry = provider.credentials["expire_time"].clone();
    let refresh_expiry = provider.credentials["refresh_token_expire_time"].clone();
    for (index, refresh) in [Value::Null, json!(""), json!(" \t ")]
        .into_iter()
        .enumerate()
    {
        local.reply(Reply::json(json!({
            "device_token":"synthetic-next-access", "refresh_token":refresh
        })));
        if index == 2 {
            local.reply(Reply::json(json!({
                "id":"synthetic-user", "organization_id":"synthetic-org"
            })));
            local.reply(Reply::json(json!({"tags":["synthetic-tag"]})));
            local.reply(Reply::encoded(json!({"result":{"status":"AGREE"}})));
        } else {
            account_replies(&local);
        }
        provider.credentials = credentials(
            run(
                &runtime,
                &plugin,
                region.channel,
                auth(&provider, AuthStep::Refresh),
                local.scope(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(
            provider.credentials["access_token"],
            "synthetic-next-access"
        );
        assert_eq!(provider.credentials["refresh_token"], "synthetic-refresh");
        assert_eq!(provider.credentials["expire_time"], access_expiry);
        assert_eq!(
            provider.credentials["refresh_token_expire_time"],
            refresh_expiry
        );
        if index == 2 {
            assert!(!provider.credentials.contains_key("account_label"));
        }
    }
    assert!(local.replies.lock().is_empty());
}

// 连接检查是只读凭据探针：真实 Wasm 边界上只发一次固定 userinfo GET，
// 成功仅由匹配的账号身份证明凭据可用，且不触碰状态、事件或生成链路。
#[tokio::test]
#[ignore = "build the release wasm32-wasip2 component first"]
async fn connection_check_region_credentials_contract() {
    const TOKEN: &str = "synthetic-check-access";
    const REFRESH: &str = "synthetic-check-refresh";
    let runtime = VendorRuntime::new().unwrap();
    let plugin = runtime.load(&artifact()).await.unwrap();
    for region in REGIONS {
        let local = LocalUpstream::new(&plugin, &[region.infer, region.openapi, region.center]);
        let mut provider = snapshot(region);
        run(
            &runtime,
            &plugin,
            region.channel,
            auth(
                &provider,
                AuthStep::Start {
                    redirect_uri: String::new(),
                    state: "synthetic-check-state".into(),
                },
            ),
            local.scope(),
        )
        .await
        .unwrap();
        profile_replies(&local, TOKEN, REFRESH);
        provider.credentials = credentials(
            run(
                &runtime,
                &plugin,
                region.channel,
                auth(&provider, AuthStep::Poll),
                local.scope(),
            )
            .await
            .unwrap(),
        );
        assert!(local.replies.lock().is_empty());
        local.requests.lock().clear();
        local.events.lock().clear();
        let state = local.state.lock().clone();
        let cases = [
            (
                "canonical id outranks the uid alias",
                json!({"id":"synthetic-user","uid":"secondary-profile-uid"}),
            ),
            ("user_id fallback", json!({"user_id":"synthetic-user"})),
            ("uid fallback", json!({"uid":"synthetic-user"})),
            (
                "non-string id falls back to user_id",
                json!({"id":7,"user_id":"synthetic-user"}),
            ),
            (
                "empty id falls back to uid",
                json!({"id":"","uid":"synthetic-user"}),
            ),
        ];
        for (label, body) in cases {
            local.reply(Reply::json(body));
            let output = run(
                &runtime,
                &plugin,
                region.channel,
                connection_check(&provider),
                local.scope(),
            )
            .await
            .unwrap_or_else(|error| panic!("{label}: {error:?}"));
            let OperationOutput::ConnectionCheck(response) = output else {
                panic!("{label}: expected a connection check result")
            };
            assert_eq!(
                response.verified,
                ConnectionCheckVerification::Credentials,
                "{label}: only the credentials were proven"
            );
            let requests = local.requests.lock();
            assert_eq!(requests.len(), 1, "{label}: exactly one userinfo read");
            let probe = &requests[0];
            assert_eq!(probe.method, "GET", "{label}");
            assert_eq!(
                probe.url,
                format!("{}/api/v1/userinfo", region.openapi),
                "{label}: the check reads the fixed regional account endpoint"
            );
            assert!(probe.body.is_empty(), "{label}: a read has no body");
            assert_eq!(
                header(probe, "Authorization"),
                format!("Bearer {TOKEN}").as_str(),
                "{label}"
            );
            assert!(
                probe.headers.iter().all(|field| !field
                    .bytes
                    .windows(REFRESH.len())
                    .any(|window| window == REFRESH.as_bytes())),
                "{label}: the refresh credential must not leave the plugin"
            );
            drop(requests);
            local.requests.lock().clear();
            assert!(
                local.replies.lock().is_empty(),
                "{label}: the check must not send another request"
            );
            assert!(
                local.events.lock().is_empty(),
                "{label}: the check must not emit events"
            );
            assert_eq!(
                *local.state.lock(),
                state,
                "{label}: the check must not write private state"
            );
        }
        println!(
            "{}: connection check proves the stored account through one userinfo read",
            region.channel
        );
    }
}

// 连接检查的错误边界：协议错误、账号不一致、HTTP 分类与出站前配置/凭据拒绝；
// 所有失败都不得回显凭据或上游响应。
#[tokio::test]
#[ignore = "build the release wasm32-wasip2 component first"]
async fn connection_check_rejection_contract() {
    const TOKEN: &str = "synthetic-check-access";
    const REFRESH: &str = "synthetic-check-refresh";
    const MARKER: &str = "synthetic-check-response-marker";
    let region = REGIONS[0];
    let other = REGIONS[1];
    let runtime = VendorRuntime::new().unwrap();
    let plugin = runtime.load(&artifact()).await.unwrap();
    let local = LocalUpstream::new(&plugin, &[region.infer, region.openapi, region.center]);
    let mut provider = snapshot(region);
    run(
        &runtime,
        &plugin,
        region.channel,
        auth(
            &provider,
            AuthStep::Start {
                redirect_uri: String::new(),
                state: "synthetic-check-rejection".into(),
            },
        ),
        local.scope(),
    )
    .await
    .unwrap();
    profile_replies(&local, TOKEN, REFRESH);
    provider.credentials = credentials(
        run(
            &runtime,
            &plugin,
            region.channel,
            auth(&provider, AuthStep::Poll),
            local.scope(),
        )
        .await
        .unwrap(),
    );
    local.requests.lock().clear();
    local.events.lock().clear();
    let state = local.state.lock().clone();
    let cases = [
        (
            "missing identity",
            200,
            Reply::json(json!({})),
            CheckExpect::InvalidResponse,
        ),
        (
            "identity of the wrong type",
            200,
            Reply::json(json!({"id":7,"user_id":false,"uid":[]})),
            CheckExpect::InvalidResponse,
        ),
        (
            "empty identities",
            200,
            Reply::json(json!({"id":"","user_id":"","uid":""})),
            CheckExpect::InvalidResponse,
        ),
        (
            "unsafe account identity",
            200,
            Reply::json(json!({"id":"synthetic-user\r\n"})),
            CheckExpect::InvalidResponse,
        ),
        (
            "2xx error envelope",
            200,
            Reply::json(json!({"id":"synthetic-user","error":{"message":MARKER}})),
            CheckExpect::InvalidResponse,
        ),
        (
            "invalid JSON body",
            200,
            Reply::raw("synthetic connection check is not JSON"),
            CheckExpect::InvalidResponse,
        ),
        (
            "another account",
            200,
            Reply::json(json!({"id":"another-account","uid":"synthetic-user"})),
            CheckExpect::Auth,
        ),
        (
            "unauthorized",
            401,
            Reply::status(401, json!({"error":{"message":MARKER}})),
            CheckExpect::Model(AiErrorKind::AuthenticationError),
        ),
        (
            "forbidden",
            403,
            Reply::status(403, json!({"error":{"message":MARKER}})),
            CheckExpect::Model(AiErrorKind::AuthorizationError),
        ),
        (
            "rate limited",
            429,
            Reply::status(429, json!({"error":{"message":MARKER}})),
            CheckExpect::Model(AiErrorKind::RateLimitError),
        ),
        (
            "unavailable",
            503,
            Reply::status(503, json!({"error":{"message":MARKER}})),
            CheckExpect::Model(AiErrorKind::ServiceUnavailable),
        ),
    ];
    for (label, status, reply, expected) in cases {
        local.reply(reply);
        let error = run(
            &runtime,
            &plugin,
            region.channel,
            connection_check(&provider),
            local.scope(),
        )
        .await
        .unwrap_err();
        expect_check_error(&error, expected, label);
        if (200..300).contains(&status) {
            assert_eq!(
                error.upstream_status(),
                None,
                "{label}: a protocol error is not an HTTP failure"
            );
        } else {
            assert_eq!(error.upstream_status(), Some(status), "{label}");
        }
        let diagnostic = error.diagnostic_message().unwrap_or_default();
        for leaked in [TOKEN, REFRESH, MARKER] {
            assert!(
                !diagnostic.contains(leaked),
                "{label}: the diagnostic must not echo {leaked}"
            );
            assert!(
                !format!("{error:?}").contains(leaked),
                "{label}: the error must not echo {leaked}"
            );
        }
        let requests = local.requests.lock();
        assert_eq!(requests.len(), 1, "{label}: one userinfo read, no retry");
        assert_eq!(
            requests[0].url,
            format!("{}/api/v1/userinfo", region.openapi),
            "{label}"
        );
        assert_eq!(
            header(&requests[0], "Authorization"),
            format!("Bearer {TOKEN}").as_str(),
            "{label}"
        );
        assert!(
            requests[0].headers.iter().all(|field| !field
                .bytes
                .windows(REFRESH.len())
                .any(|window| window == REFRESH.as_bytes())),
            "{label}: the refresh credential must not leave the plugin"
        );
        drop(requests);
        local.requests.lock().clear();
        assert!(local.replies.lock().is_empty(), "{label}");
        assert!(local.events.lock().is_empty(), "{label}");
        assert_eq!(*local.state.lock(), state, "{label}");
    }
    let mut missing = provider.clone();
    missing.credentials.clear();
    let mut crossed = provider.clone();
    crossed
        .credentials
        .insert("region".into(), json!(other.channel));
    let mut inconsistent = provider.clone();
    inconsistent
        .credentials
        .insert("subject_id".into(), json!("synthetic-other-subject"));
    let mut retired = snapshot(other);
    retired.base_url = "https://api2.qoder.sh".into();
    let error = run(
        &runtime,
        &plugin,
        other.channel,
        connection_check(&retired),
        local.scope(),
    )
    .await
    .unwrap_err();
    expect_check_error(&error, CheckExpect::Invalid, "retired Global origin");
    assert!(local.requests.lock().is_empty());
    let mut relocated = provider.clone();
    relocated.base_url = other.infer.into();
    let mut illegal = provider.clone();
    illegal
        .options
        .insert("machine_os".into(), json!("synthetic_os"));
    let mut unknown = provider.clone();
    unknown
        .options
        .insert("model_ids".into(), json!(["ignored"]));
    let preflight = [
        ("missing credentials", missing, CheckExpect::Auth),
        (
            "credentials from another region",
            crossed,
            CheckExpect::Auth,
        ),
        (
            "inconsistent credential identity",
            inconsistent,
            CheckExpect::Auth,
        ),
        (
            "base URL outside the selected region",
            relocated,
            CheckExpect::Invalid,
        ),
        ("invalid client options", illegal, CheckExpect::Invalid),
        ("unknown client options", unknown, CheckExpect::Invalid),
    ];
    for (label, candidate, expected) in preflight {
        let error = run(
            &runtime,
            &plugin,
            region.channel,
            connection_check(&candidate),
            local.scope(),
        )
        .await
        .unwrap_err();
        expect_check_error(&error, expected, label);
        assert_eq!(
            error.upstream_status(),
            None,
            "{label}: rejected before egress"
        );
        assert!(
            local.requests.lock().is_empty(),
            "{label}: rejected before egress"
        );
        assert!(local.replies.lock().is_empty(), "{label}");
        assert!(local.events.lock().is_empty(), "{label}");
        assert_eq!(*local.state.lock(), state, "{label}");
    }
    assert!(local.replies.lock().is_empty());
    println!(
        "connection check: protocol/account/HTTP classification, redaction, and pre-egress rejection"
    );
}

// 通过真实 Wasm 的外部边界验证 ID 契约：宿主会话键 → session_id 的确定性转换，
// 以及请求级 ID 的生命周期；不调用插件内部映射函数。
#[tokio::test]
#[ignore = "build the release wasm32-wasip2 component first"]
async fn native_identity_lifecycle_boundary_contract() {
    let region = REGIONS[0];
    let mut seen_requests = std::collections::BTreeSet::new();

    // 每个 VendorRuntime + load 等价一次插件重载：不得依赖任何实例内映射或持久化表。
    for reload in 0..2 {
        let runtime = VendorRuntime::new().unwrap();
        let plugin = runtime.load(&artifact()).await.unwrap();
        let local = LocalUpstream::new(&plugin, &[region.infer, region.openapi, region.center]);
        let mut provider = snapshot(region);
        run(
            &runtime,
            &plugin,
            region.channel,
            auth(
                &provider,
                AuthStep::Start {
                    redirect_uri: String::new(),
                    state: format!("synthetic-identity-state-{reload}"),
                },
            ),
            local.scope(),
        )
        .await
        .unwrap();
        profile_replies(
            &local,
            "synthetic-identity-token",
            "synthetic-identity-refresh",
        );
        provider.credentials = credentials(
            run(
                &runtime,
                &plugin,
                region.channel,
                auth(&provider, AuthStep::Poll),
                local.scope(),
            )
            .await
            .unwrap(),
        );

        // (metadata, expected session and prompt IDs; None means a fresh random v4)
        let cases: [(Option<Value>, Option<&str>, Option<&str>); 9] = [
            (
                Some(json!("user-run-a")),
                Some("df352d67-b004-4662-8b31-494dc95f5c74"),
                Some("2404ee96-41bb-41d6-807b-cd3fbae78dfb"),
            ),
            (
                Some(json!("user-run-b")),
                Some("8da1458d-0507-4290-84e5-b170af8a88ca"),
                Some("2404ee96-41bb-41d6-807b-cd3fbae78dfb"),
            ),
            (
                Some(json!("user-run-a")),
                Some("df352d67-b004-4662-8b31-494dc95f5c74"),
                Some("b914bb80-a5e3-41a9-bcd4-5282d060b7e4"),
            ),
            (
                Some(json!("你好\r\n\u{0}x")),
                Some("459ab3ba-9c26-41e5-a5e9-8e60c217ff44"),
                Some("d90796a0-9199-400b-be7a-609c4c8b4efb"),
            ),
            (
                Some(json!("\u{0}")),
                Some("234bc72d-d33f-46ef-93b9-3c29f5abe840"),
                Some("ea7dea10-9b12-44f0-a6db-07cae4a131e7"),
            ),
            (Some(json!("")), None, None),
            (Some(json!(7)), None, None),
            (Some(json!(["user-run-a"])), None, None),
            (None, None, None),
        ];
        let first_seed = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let second_seed = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let legacy_session = "df352d67-b004-4662-8b31-494dc95f5c74";
        // 同一对话、同一提示的 A → B → A，预期值独立于插件实现。
        let trajectory = [
            (
                json!({"trajectory_epoch":0,"execution_session_id":first_seed}),
                Some(legacy_session),
            ),
            (
                json!({"trajectory_epoch":1,"execution_session_id":first_seed}),
                Some("d873930e-d131-4f6c-9ad9-cf45be309eed"),
            ),
            (
                json!({"trajectory_epoch":2,"execution_session_id":second_seed}),
                Some("3d4a2453-2290-4cba-8832-9cb7c0d75f30"),
            ),
            (json!({"trajectory_epoch":1}), None),
            (json!({"trajectory_epoch":1}), None),
            (
                json!({"trajectory_epoch":2,"execution_session_id":second_seed.to_uppercase()}),
                None,
            ),
            (
                json!({"trajectory_epoch":"1","execution_session_id":first_seed}),
                None,
            ),
            (json!({"trajectory_epoch":null}), None),
        ];
        let cases =
            cases
                .into_iter()
                .map(|case| (case, json!({})))
                .chain(trajectory.into_iter().map(|(metadata, expected)| {
                    (
                        (
                            Some(json!("user-run-a")),
                            expected,
                            Some("2404ee96-41bb-41d6-807b-cd3fbae78dfb"),
                        ),
                        metadata,
                    )
                }));
        let mut fresh_sessions = std::collections::BTreeSet::new();
        let mut fresh_prompts = std::collections::BTreeSet::new();
        for (index, ((affinity, expected, expected_prompt), metadata)) in cases.enumerate() {
            if index == 2 {
                // 令牌轮换不能改变同一宿主作用域的会话身份，也不能重用请求级 ID。
                let rotated = format!("synthetic-identity-rotated-{reload}");
                local.reply(Reply::json(json!({"device_token":rotated})));
                account_replies(&local);
                provider.credentials = credentials(
                    run(
                        &runtime,
                        &plugin,
                        region.channel,
                        auth(&provider, AuthStep::Refresh),
                        local.scope(),
                    )
                    .await
                    .unwrap(),
                );
                assert_eq!(provider.credentials["access_token"], rotated);
                assert_eq!(
                    provider.credentials["refresh_token"],
                    "synthetic-identity-refresh"
                );
            }
            let mut call = provider.clone();
            call.operation_metadata.remove("client_conversation_id");
            call.operation_metadata
                .extend(metadata.as_object().unwrap().clone());
            if let Some(value) = affinity {
                call.operation_metadata
                    .insert("client_conversation_id".into(), value.clone());
                call.operation_metadata.insert(
                    "user_prompt_id".into(),
                    match index {
                        1 => json!("user-run-a"),
                        2 => json!("user-run-b"),
                        _ => value.clone(),
                    },
                );
            }
            // 客户端可控字段：canonical 会话参数与入口 metadata 都不能进入上游身份。
            let mut input = request();
            input.parameters.session.id = Some("client-session".into());
            input.parameters.session.request_id = Some("client-request".into());
            input.parameters.session.root_turn_id = Some("client-root".into());
            input.meta.vendor.ingress.insert(
                "__stravia_generation_session_id".into(),
                json!("client-controlled-session"),
            );
            let completed = envelope(json!({
                "id":"synthetic-identity-response","model":"synthetic-model",
                "choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]
            })) + "event: finish\ndata: {}\n\n";
            local.reply(Reply::stream(&completed, 7));
            run(
                &runtime,
                &plugin,
                region.channel,
                OperationInput::Infer {
                    provider: call,
                    request: input,
                },
                local.scope(),
            )
            .await
            .unwrap();
            let requests = local.requests.lock();
            let body = verify_signed(
                requests.last().unwrap(),
                region.infer,
                "/api/v2/service/pro/sse/agent_chat_generation",
                "synthetic-user",
            )
            .unwrap();
            let session = body["session_id"].as_str().unwrap();
            let parsed = uuid::Uuid::parse_str(session).unwrap();
            assert_eq!(parsed.hyphenated().to_string(), session, "case {index}");
            assert_eq!(parsed.get_version_num(), 4, "case {index}");
            match expected {
                Some(expected) => assert_eq!(session, expected, "case {index} reload {reload}"),
                None => {
                    assert_ne!(session, legacy_session);
                    assert!(
                        fresh_sessions.insert(session.to_owned()),
                        "case {index}: unusable affinity must create a fresh session"
                    );
                }
            }
            for forged in [
                first_seed,
                second_seed,
                "client-session",
                "client-controlled-session",
                "client-request",
                "client-root",
            ] {
                assert!(
                    !body.to_string().contains(forged),
                    "case {index}: client-controlled {forged} reached the upstream body"
                );
            }
            // An infer attempt has a fresh request ID; a valid prompt ID is stable.
            assert_eq!(body["request_id"], body["chat_record_id"]);
            assert_eq!(body["request_set_id"], body["business"]["id"]);
            assert_ne!(body["request_id"], body["request_set_id"]);
            for key in ["request_id", "request_set_id"] {
                let id = body[key].as_str().unwrap();
                assert_eq!(uuid::Uuid::parse_str(id).unwrap().get_version_num(), 4);
            }
            assert!(seen_requests.insert(body["request_id"].as_str().unwrap().to_owned()));
            let prompt = body["request_set_id"].as_str().unwrap();
            match expected_prompt {
                Some(expected) => assert_eq!(prompt, expected, "case {index} reload {reload}"),
                None => assert!(
                    fresh_prompts.insert(prompt.to_owned()),
                    "case {index}: unusable prompt must create a fresh ID"
                ),
            }
            assert_ne!(body["request_id"], body["session_id"]);
            assert_ne!(body["request_set_id"], body["session_id"]);
        }
    }
    println!(
        "identity: stable session mapping across plugin reloads, session isolation, malformed affinity, forged fields, fresh request IDs"
    );
}
