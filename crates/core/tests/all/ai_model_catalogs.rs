//! Ports of the generated model-catalog metadata suites:
//!
//! - `baseten-models.test.ts` (catalog cases; the `chat_template_args`
//!   payload cases live in `tests/ai_openai_completions.rs`)
//! - `fireworks-models.test.ts` (catalog cases; the Anthropic payload
//!   describe lives in `tests/ai_anthropic_payload.rs`)
//! - `together-models.test.ts` (3 cases)
//! - `xiaomi-models.test.ts` (2 it.each blocks x 4 providers)
//! - `zai-coding-plan-models.test.ts` (3 cases)
//! - `model-catalog-types.test.ts` (the runtime case; the `expectTypeOf`
//!   half is a compile-time TypeScript type-level check — N/A in Rust)
//! - `openrouter-cache-control-models.test.ts` (1 block, it.each x 4)
//! - `model-data-validation.test.ts` (ported as embedded-catalog integrity
//!   checks; the dir-reading/manifest-hash/script-stamp mechanics are
//!   TypeScript codegen-script concerns — N/A, see the section comment)
//!
//! The TS suites read the generated catalogs (`getModel`/`getModels`/
//! `getBuiltinModel`); the Rust port reads the same data through the
//! embedded catalog (`src/ai/data/models.generated.json`, exported from the
//! TypeScript oracle during the port). The
//! env cases set `process.env` in TS; the port injects a scoped
//! `ProviderEnv` instead of mutating process env. The two Fireworks payload
//! assertions (`prompt_cache_retention`, `reasoning_effort`) capture the
//! outgoing JSON body through a mock `HttpFetch` transport, which is the
//! same observable surface as the TS `onPayload` hook.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use holt_core::ai::api::openai_completions::stream_simple;
use holt_core::ai::env_api_keys::{find_env_keys, get_env_api_key};
use holt_core::ai::models::{calculate_cost, get_supported_thinking_levels};
use holt_core::ai::providers::builtin::builtin_models;
use holt_core::ai::types::{
    CacheControlFormat, CacheRetention, ChatTemplateKwargValue, ChatTemplateKwargs, Context,
    DeferredToolsMode, MaxTokensField, Message, Model, ModelCompat, ModelCost, ModelCostRates,
    ModelInput, ModelThinkingLevel, ProviderEnv, ProviderRequestOptions, SimpleStreamOptions,
    StreamOptions, ThinkingFormat, ThinkingLevel, ThinkingLevelMap, ThinkingVariable, Usage,
    UserContent, UserMessage,
};
use holt_core::ai::utils::http::{HttpBody, HttpFetch, HttpFetchError, HttpRequest, HttpResponse};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Port of the TS `getModel`/`getBuiltinModel` catalog lookups (both collapse
/// to the same built-in catalog read in Rust).
fn get_model(provider: &str, model_id: &str) -> Model {
    holt_core::ai::providers::builtin::get_builtin_model(provider, model_id)
        .unwrap_or_else(|| panic!("missing model {provider}/{model_id}"))
}

/// Port of the TS `getModels(provider)` catalog read.
fn get_models(provider: &str) -> Vec<Model> {
    holt_core::ai::providers::builtin::get_builtin_models(provider)
}

/// The `cost: { input, output, cacheRead, cacheWrite }` fixture shape.
fn cost(input: f64, output: f64, cache_read: f64, cache_write: f64) -> ModelCost {
    ModelCost {
        rates: ModelCostRates {
            input: input.into(),
            output: output.into(),
            cache_read: cache_read.into(),
            cache_write: cache_write.into(),
        },
        tiers: None,
    }
}

#[test]
fn vercel_gateway_catalog_matches_published_pricing_and_output_limit() {
    assert_eq!(
        get_model("vercel-ai-gateway", "alibaba/qwen3.8-27b").cost,
        cost(0.5, 3.0, 0.1, 0.0)
    );
    assert_eq!(
        get_model("vercel-ai-gateway", "bytedance/seed-2.1-turbo").max_tokens,
        262_144
    );
}

#[test]
fn mistral_5_preview_routes_use_their_gateways_own_reasoning_controls() {
    for variant in ["flash", "nano"] {
        for (provider, prefix, api, levels) in [
            (
                "openrouter",
                "mistralai",
                "openai-completions",
                vec![
                    ModelThinkingLevel::Low,
                    ModelThinkingLevel::High,
                    ModelThinkingLevel::Max,
                ],
            ),
            (
                "vercel-ai-gateway",
                "mistral",
                "openai-responses",
                vec![
                    ModelThinkingLevel::Low,
                    ModelThinkingLevel::High,
                    ModelThinkingLevel::Max,
                ],
            ),
        ] {
            let model = get_model(provider, &format!("{prefix}/mistral-5-{variant}"));
            assert_eq!(model.api, api);
            assert_eq!(model.context_window, 1_048_576);
            assert_eq!(model.max_tokens, 262_144);
            assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
            assert_eq!(get_supported_thinking_levels(&model), levels);
        }
    }
}

#[test]
fn vercel_inkling_2_small_and_gemma_4_31b_use_gateway_token_limits() {
    assert_eq!(
        get_model("vercel-ai-gateway", "thinkingmachines/inkling-2-small").max_tokens,
        131_072
    );
    assert_eq!(
        get_model("vercel-ai-gateway", "google/gemma-4-31b-it").context_window,
        256_000
    );
}

#[test]
fn muse_ember_1_1_uses_each_gateways_own_output_limit_and_transport() {
    let id = "meta/muse-ember-1.1";
    for (provider, api, output) in [
        ("openrouter", "openai-completions", 524_288),
        ("vercel-ai-gateway", "anthropic-messages", 1_048_576),
    ] {
        let model = get_model(provider, id);
        assert_eq!(model.api, api);
        assert_eq!(model.context_window, 1_048_576);
        assert_eq!(model.max_tokens, output);
        assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
        assert!(model.reasoning);
    }

    let go = get_model("opencode-go", "muse-ember-1.1");
    assert_eq!(go.api, "openai-responses");
    assert_eq!(go.base_url, "https://opencode.ai/inference/go/openai/v1");
    assert_eq!(go.context_window, 1_048_576);
    assert_eq!(go.max_tokens, 270_000);
    assert_eq!(go.cost, cost(0.07, 0.35, 0.002, 0.0));
}

#[test]
fn unavailable_qwen_flash_next_leaves_both_inference_gateways() {
    for (provider, id) in [
        ("openrouter", "qwen/qwen3.8-flash-next"),
        ("huggingface", "Qwen/Qwen3.8-Flash-Next"),
    ] {
        assert!(get_models(provider).iter().all(|model| model.id != id));
    }
    get_model("openrouter", "qwen/qwen3.8-flash");
}

#[test]
fn openrouter_qwen_tee_records_use_the_encrypted_routes_limits_and_prices() {
    for (id, sibling, max_tokens, expected_cost) in [
        (
            "qwen/qwen3.5-27b:tee",
            "qwen/qwen3.5-27b",
            235_929,
            cost(0.18, 1.5, 0.045, 0.0),
        ),
        (
            "qwen/qwen3.8-27b:tee",
            "qwen/qwen3.8-27b",
            65_536,
            cost(0.034, 1.25, 0.01632, 0.0),
        ),
    ] {
        let model = get_model("openrouter", id);
        let sibling = get_model("openrouter", sibling);
        assert_eq!(model.id, id);
        assert_eq!(model.api, sibling.api);
        assert_eq!(model.base_url, sibling.base_url);
        assert_eq!(model.context_window, 262_144);
        assert_eq!(model.max_tokens, max_tokens);
        assert_eq!(model.cost, expected_cost);
    }
}

#[test]
fn openrouter_single_route_limits_match_the_advertised_output_cap() {
    for id in [
        "bytedance-seed/seed-2-1-turbo",
        "inclusionai/ling-3.2-flash",
    ] {
        let model = get_model("openrouter", id);
        assert_eq!(model.context_window, 262_144);
        assert_eq!(model.max_tokens, 235_929);
    }
}

#[test]
fn openrouter_inkling_matches_the_documented_output_cap() {
    let model = get_model("openrouter", "thinkingmachines/inkling");
    assert_eq!(model.context_window, 1_048_576);
    assert_eq!(model.max_tokens, 262_144);
}

#[test]
fn deepseek_flash_1214_is_available_without_replacing_the_1017_routes() {
    let id = "deepseek/deepseek-v4.1-flash-1214";
    for (provider, output) in [("openrouter", 393_216), ("vercel-ai-gateway", 262_144)] {
        let model = get_model(provider, id);
        assert_eq!(model.context_window, 1_048_576);
        assert_eq!(model.max_tokens, output);
        assert_eq!(
            model.api,
            get_model(provider, "deepseek/deepseek-v4.1-flash-1017").api
        );
    }
    for (provider, id) in [
        ("deepseek", "deepseek-flash"),
        ("opencode", "deepseek-v4.1-flash"),
        ("opencode-go", "deepseek-v4.1-flash"),
    ] {
        assert_eq!(get_model(provider, id).name, "DeepSeek V4.1 Flash 1214");
    }
}

#[test]
fn deepseek_flash_1214_uses_each_new_routes_own_limits_and_transport() {
    for (provider, id, sibling, context, output) in [
        (
            "baseten",
            "deepseek-ai/DeepSeek-V4.1-Flash-1214",
            "deepseek-ai/DeepSeek-V4.1-Flash-1017",
            1_048_576,
            262_144,
        ),
        (
            "cloudflare-workers-ai",
            "@cf/deepseek-ai/deepseek-v4.1-flash-1214",
            "@cf/deepseek-ai/deepseek-v4.1-flash-1017",
            1_048_576,
            384_000,
        ),
        (
            "opencode",
            "deepseek-v4.1-flash-fast",
            "deepseek-v4.1-flash",
            1_000_000,
            384_000,
        ),
        (
            "opencode-go",
            "deepseek-v4.1-flash-fast",
            "deepseek-v4.1-flash",
            1_000_000,
            384_000,
        ),
    ] {
        let model = get_model(provider, id);
        let sibling = get_model(provider, sibling);
        assert_eq!(model.api, sibling.api);
        assert_eq!(model.base_url, sibling.base_url);
        assert_eq!(model.context_window, context);
        assert_eq!(model.max_tokens, output);
        assert!(model.input.contains(&ModelInput::Image));
        let efforts = get_supported_thinking_levels(&model);
        assert!(efforts.contains(&ModelThinkingLevel::Low));
        assert!(efforts.contains(&ModelThinkingLevel::High));
        assert!(efforts.contains(&ModelThinkingLevel::Max));
        assert!(!efforts.contains(&ModelThinkingLevel::Xhigh));
    }
}

#[test]
fn cloudflare_1017_alias_preserves_the_id_and_uses_1214_limits() {
    let alias = get_model(
        "cloudflare-workers-ai",
        "@cf/deepseek-ai/deepseek-v4.1-flash-1017",
    );
    let current = get_model(
        "cloudflare-workers-ai",
        "@cf/deepseek-ai/deepseek-v4.1-flash-1214",
    );
    assert_eq!(alias.name, "DeepSeek V4.1 Flash 1214 (1017 alias)");
    assert_eq!(alias.context_window, current.context_window);
    assert_eq!(alias.max_tokens, 384_000);
    assert_eq!(alias.max_tokens, current.max_tokens);
    assert_eq!(alias.api, current.api);
    assert_eq!(alias.thinking_level_map, current.thinking_level_map);
}

#[test]
fn huggingface_keeps_the_relisted_deepseek_v3_route() {
    let model = get_model("huggingface", "deepseek-ai/DeepSeek-V3");
    assert_eq!(model.context_window, 163_840);
    assert_eq!(model.max_tokens, 8_192);
    get_model("huggingface", "deepseek-ai/DeepSeek-V3.1");
    get_model("huggingface", "deepseek-ai/DeepSeek-V3.2");
}

#[test]
fn ant_ling_retires_the_two_expired_direct_flash_ids() {
    let models = get_models("ant-ling");
    for id in ["Ling-3.0-flash", "Ling-3.0-flash-VL"] {
        assert!(models.iter().all(|model| model.id != id), "{id}");
    }
    for id in [
        "Ling-3.0-tiny",
        "Ling-3.1-flash",
        "Ling-3.2-flash",
        "Ling-3.2-air",
        "Ling-3.3-flash",
    ] {
        get_model("ant-ling", id);
    }
}

#[test]
fn openrouter_batch_output_limits_follow_exact_serving_routes() {
    for (id, context, output) in [
        ("deepseek/deepseek-v4-flash-0731:batch", 1_048_576, 384_000),
        ("meta/muse-glimmer-30b:batch", 131_072, 16_384),
        ("moonshotai/kimi-k3:batch", 1_048_576, 16_384),
        ("thinkingmachines/inkling-small:batch", 524_288, 262_144),
    ] {
        let model = get_model("openrouter", id);
        assert_eq!(model.context_window, context, "{id}");
        assert_eq!(model.max_tokens, output, "{id}");
    }
}

#[test]
fn openrouter_glm_53_free_matches_the_serving_route() {
    let model = get_model("openrouter", "z-ai/glm-5.3:free");
    assert_eq!(model.context_window, 1_048_576);
    assert_eq!(model.max_tokens, 943_718);
    assert_eq!(model.cost, cost(0.0, 0.0, 0.0, 0.0));
    assert_eq!(
        get_supported_thinking_levels(&model),
        [
            ModelThinkingLevel::Low,
            ModelThinkingLevel::High,
            ModelThinkingLevel::Max,
        ]
    );
    let paid = get_model("openrouter", "z-ai/glm-5.3");
    assert_eq!(model.api, paid.api);
    assert_eq!(model.thinking_level_map, paid.thinking_level_map);
}

#[test]
fn openrouter_glm_54_tee_uses_its_own_serving_route() {
    let model = get_model("openrouter", "z-ai/glm-5.4:tee");
    let ordinary = get_model("openrouter", "z-ai/glm-5.4");
    assert_eq!(model.api, ordinary.api);
    assert_eq!(model.base_url, ordinary.base_url);
    assert_eq!(model.context_window, 262_144);
    assert_eq!(ordinary.context_window, 1_048_576);
    assert_eq!(model.max_tokens, 131_072);
    assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
    assert_eq!(model.cost, cost(1.4, 4.4, 0.25998, 0.0));
    assert_eq!(
        get_supported_thinking_levels(&model),
        [
            ModelThinkingLevel::Low,
            ModelThinkingLevel::High,
            ModelThinkingLevel::Max,
        ]
    );
}

#[test]
fn expired_codestral_routes_leave_both_gateways() {
    for (provider, id) in [
        ("openrouter", "mistralai/codestral-2508"),
        ("vercel-ai-gateway", "mistral/codestral"),
    ] {
        assert!(get_models(provider).iter().all(|model| model.id != id));
    }
    get_model("openrouter", "mistralai/mistral-5-flash");
    get_model("vercel-ai-gateway", "mistral/mistral-5-flash");
}

#[test]
fn retired_ling_vision_route_leaves_openrouter_but_not_vercel() {
    let id = "inclusionai/ling-3.0-flash-vl";
    assert!(get_models("openrouter").iter().all(|model| model.id != id));
    get_model("vercel-ai-gateway", id);
    get_model("openrouter", "inclusionai/ling-3.2-flash");
}

#[test]
fn minimax_m4_highspeed_keeps_each_regions_m4_contract() {
    for provider in ["minimax", "minimax-cn"] {
        let standard = get_model(provider, "MiniMax-M4");
        let highspeed = get_model(provider, "MiniMax-M4-Highspeed");
        assert_eq!(highspeed.api, standard.api);
        assert_eq!(highspeed.base_url, standard.base_url);
        assert_eq!(highspeed.context_window, 1_000_000);
        assert_eq!(highspeed.max_tokens, 262_144);
        assert_eq!(highspeed.thinking_level_map, standard.thinking_level_map);
    }
}

#[test]
fn openrouter_reference_price_refresh_updates_base_and_long_context_rates() {
    let qwen = get_model("openrouter", "qwen/qwen3.7-plus");
    assert_eq!(qwen.cost.rates, cost(0.2208, 0.8808, 0.0448, 0.2752).rates);
    let tiers = qwen
        .cost
        .tiers
        .as_deref()
        .expect("Qwen3.7 Plus long-context rate");
    assert_eq!(tiers.len(), 1);
    assert_eq!(tiers[0].input_tokens_above, 256_000);
    assert_eq!(tiers[0].rates, cost(0.6608, 2.6408, 0.1328, 0.8256).rates);
    assert_eq!(
        get_model("openrouter", "z-ai/glm-5.1").cost,
        cost(0.9394, 2.9524, 0.17446, 0.0)
    );
}

#[test]
fn openrouter_catalog_matches_confirmed_route_limits_and_prices() {
    let gemini = get_model("openrouter", "google/gemini-2.5-flash-lite");
    let sibling = get_model("openrouter", "google/gemini-2.5-flash-lite:batch");
    assert_eq!(gemini.api, sibling.api);
    assert_eq!(gemini.base_url, sibling.base_url);
    assert_eq!(gemini.context_window, 1_048_576);
    assert_eq!(gemini.max_tokens, 65_535);
    assert_eq!(gemini.cost, cost(0.1, 0.4, 0.01, 0.083333));

    let qwen = get_model("openrouter", "qwen/qwen3.5-397b-a17b");
    assert_eq!(qwen.max_tokens, 81_920);
    assert_eq!(qwen.cost, cost(0.45, 3.0, 0.22, 0.0));

    let deepseek = get_model("openrouter", "deepseek/deepseek-v4-pro-0813");
    assert_eq!(deepseek.cost, cost(0.55, 2.0, 0.3, 0.0));

    let qwen_36 = get_model("openrouter", "qwen/qwen3.6-35b-a3b");
    assert_eq!(qwen_36.cost, cost(0.11, 0.824, 0.099, 0.0));

    let ergo = get_model("openrouter", "amazon/ergo-1.0:tee");
    assert_eq!(ergo.cost, cost(0.765, 2.385, 0.025628, 0.0));
}

/// Builds a `thinkingLevelMap` from explicit entries (absent keys stay
/// absent, `None` marks a level unsupported with a `null` value).
fn level_map(entries: &[(ModelThinkingLevel, Option<&str>)]) -> ThinkingLevelMap {
    entries
        .iter()
        .map(|(level, value)| (*level, value.map(str::to_string)))
        .collect()
}

fn chat_template_args(pairs: &[(&str, ChatTemplateKwargValue)]) -> ChatTemplateKwargs {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect()
}

/// `{ enable_thinking: { $var: "thinking.enabled" } }`.
fn enable_thinking_var() -> ChatTemplateKwargValue {
    ChatTemplateKwargValue::Variable {
        variable: ThinkingVariable::Enabled,
        omit_when_off: None,
    }
}

/// Scoped env standing in for the TS `process.env.X = ...` mutations.
fn scoped_env(pairs: &[(&str, &str)]) -> ProviderEnv {
    pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

fn test_context() -> Context {
    Context {
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("test".to_string()),
            timestamp: 0,
            role: holt_core::ai::types::RoleUser,
        })],
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Mock openai-completions transport (copied from tests/ai_openai_completions.rs)
// ---------------------------------------------------------------------------

/// The chunk yielded by every TS SDK mock / `onPayload` capture.
fn ok_chunk() -> Value {
    json!({
        "choices": [{"delta": {}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 1,
            "completion_tokens": 1,
            "prompt_tokens_details": {"cached_tokens": 0},
            "completion_tokens_details": {"reasoning_tokens": 0},
        },
    })
}

fn chunk_events(chunks: &[Value]) -> String {
    chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect()
}

/// Mock transport returning canned SSE data and capturing requests.
struct RecordingFetch {
    body: String,
    requests: Mutex<Vec<HttpRequest>>,
}

impl RecordingFetch {
    fn new(body: String) -> Self {
        Self {
            body,
            requests: Mutex::new(Vec::new()),
        }
    }

    fn request(&self) -> HttpRequest {
        self.requests
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("request captured")
    }
}

impl HttpFetch for RecordingFetch {
    fn fetch<'a>(
        &'a self,
        request: HttpRequest,
    ) -> futures::future::BoxFuture<'a, Result<HttpResponse, HttpFetchError>> {
        self.requests.lock().unwrap().push(request);
        let body = self.body.clone();
        Box::pin(async move {
            Ok(HttpResponse {
                status: 200,
                headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
                body: Box::pin(futures::stream::iter(vec![Ok(bytes::Bytes::from(body))])),
            })
        })
    }
}

/// The `streamSimple` + `onPayload` capture of the TS suites: returns the
/// JSON payload that left the process.
async fn capture_simple_payload(model: &Model, options: SimpleStreamOptions) -> Value {
    let fetch = Arc::new(RecordingFetch::new(chunk_events(&[ok_chunk()])));
    let options = SimpleStreamOptions {
        base: StreamOptions {
            base: ProviderRequestOptions {
                fetch: Some(fetch.clone()),
                ..options.base.base
            },
            ..options.base
        },
        ..options
    };
    let _ = stream_simple(model, &test_context(), Some(&options))
        .result()
        .await;
    match &fetch.request().body {
        HttpBody::Json(value) => value.clone(),
        _ => panic!("expected JSON body"),
    }
}

// ---------------------------------------------------------------------------
// Baseten models (baseten-models.test.ts)
// ---------------------------------------------------------------------------

#[test]
fn registers_glm_5_2_as_the_default_openai_compatible_reasoning_model() {
    let model = get_model("baseten", "zai-org/GLM-5.2");

    assert_eq!(model.api, "openai-completions");
    assert_eq!(model.provider, "baseten");
    assert_eq!(model.base_url, "https://inference.baseten.co/v1");
    assert!(model.reasoning);
    assert_eq!(
        model.thinking_level_map,
        Some(level_map(&[
            (ModelThinkingLevel::Off, Some("none")),
            (ModelThinkingLevel::Minimal, None),
            (ModelThinkingLevel::Low, Some("low")),
            (ModelThinkingLevel::Medium, None),
            (ModelThinkingLevel::High, Some("high")),
            (ModelThinkingLevel::Xhigh, None),
            (ModelThinkingLevel::Max, Some("max")),
        ]))
    );
    assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
    assert_eq!(model.context_window, 1_048_576);
    assert_eq!(model.max_tokens, 131_072);
    assert_eq!(model.cost, cost(1.4, 4.4, 0.14, 0.0));

    // The TS `toMatchObject` checks this compat subset.
    let compat = model.compat.expect("baseten GLM-5.2 compat");
    assert_eq!(compat.supports_store, Some(false));
    assert_eq!(compat.supports_developer_role, Some(false));
    assert_eq!(compat.supports_reasoning_effort, Some(true));
    assert_eq!(compat.supports_usage_in_streaming, Some(true));
    assert_eq!(compat.max_tokens_field, Some(MaxTokensField::MaxTokens));
    assert_eq!(compat.supports_strict_mode, Some(true));
    assert_eq!(compat.supports_long_cache_retention, Some(false));
    assert_eq!(compat.thinking_format, Some(ThinkingFormat::Baseten));
    assert_eq!(
        compat.chat_template_args,
        Some(chat_template_args(&[(
            "enable_thinking",
            enable_thinking_var()
        )]))
    );
}

/// Baseten rides a model's thinking on `chat_template_args` alone — no
/// `reasoning_effort` — with the ladder's own values for the levels it
/// names. Pinned on a row the refresh writes itself, so one that touched the
/// transport the catalog keeps (`compat`) is caught here. (The TS suite's
/// Nemotron 3 Ultra went with its row: Baseten deprecated it on models.dev.)
#[test]
fn models_kimi_k3_1_pro_on_baseten_rides_enable_thinking_without_reasoning_effort() {
    let model = get_model("baseten", "moonshotai/Kimi-K3.1-Pro");

    assert_eq!(
        model.thinking_level_map,
        Some(level_map(&[
            (ModelThinkingLevel::Off, Some("none")),
            (ModelThinkingLevel::Minimal, None),
            (ModelThinkingLevel::Low, Some("low")),
            (ModelThinkingLevel::Medium, Some("medium")),
            (ModelThinkingLevel::High, Some("high")),
            (ModelThinkingLevel::Xhigh, None),
            (ModelThinkingLevel::Max, Some("max")),
        ]))
    );
    let compat = model.compat.clone().expect("baseten Kimi K3.1 Pro compat");
    assert_eq!(compat.supports_reasoning_effort, Some(false));
    assert_eq!(compat.thinking_format, Some(ThinkingFormat::Baseten));
    assert_eq!(
        compat.chat_template_args,
        Some(chat_template_args(&[(
            "enable_thinking",
            enable_thinking_var()
        )]))
    );
    assert_eq!(
        get_supported_thinking_levels(&model),
        vec![
            ModelThinkingLevel::Off,
            ModelThinkingLevel::Low,
            ModelThinkingLevel::Medium,
            ModelThinkingLevel::High,
            ModelThinkingLevel::Max,
        ]
    );

    // The trailing `streamSimple` payload assertions (`chat_template_args`
    // / `reasoning_effort`) are the Baseten payload cases ported in
    // tests/ai_openai_completions.rs.
}

#[test]
fn baseten_catalog_matches_model_api_output_limits() {
    for (id, output) in [
        ("deepseek-ai/DeepSeek-V4-Pro-0813", 384_000),
        ("moonshotai/Kimi-K3", 131_072),
        ("openai/gpt-oss-120b", 131_072),
        ("zai-org/GLM-5.2", 131_072),
        ("zai-org/GLM-5.3", 131_072),
        ("zai-org/GLM-5.3-Fast", 131_072),
        ("zai-org/GLM-5.3-Flash", 524_288),
        ("moonshotai/Kimi-K3.1-Pro", 131_072),
        ("zai-org/GLM-5.4", 131_072),
    ] {
        assert_eq!(get_model("baseten", id).max_tokens, output, "{id}");
    }
    assert_eq!(
        get_model("baseten", "openai/gpt-oss-120b").context_window,
        131_072
    );
}

#[test]
fn resolves_baseten_api_key_from_the_environment() {
    let env = scoped_env(&[("BASETEN_API_KEY", "test-baseten-key")]);

    assert_eq!(
        find_env_keys("baseten", Some(&env)),
        Some(vec!["BASETEN_API_KEY".to_string()])
    );
    assert_eq!(
        get_env_api_key("baseten", Some(&env)),
        Some("test-baseten-key".to_string())
    );
}

// ---------------------------------------------------------------------------
// Fireworks models (fireworks-models.test.ts, catalog cases)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn omits_unsupported_long_cache_retention_for_kimi_k3() {
    for model_id in [
        "accounts/fireworks/models/kimi-k3",
        "accounts/fireworks/routers/kimi-k3-fast",
    ] {
        let model = get_model("fireworks", model_id);
        let payload = capture_simple_payload(
            &model,
            SimpleStreamOptions {
                base: StreamOptions {
                    base: ProviderRequestOptions {
                        api_key: Some("test-fireworks-key".to_string()),
                        ..Default::default()
                    },
                    cache_retention: Some(CacheRetention::Long),
                    session_id: Some("test-fireworks-session".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await;

        assert!(payload.get("prompt_cache_retention").is_none());
    }
}

#[tokio::test]
async fn routes_kimi_k3_through_the_openai_compatible_api_with_native_effort_controls() {
    let base = get_model("fireworks", "accounts/fireworks/models/kimi-k3");
    let fast = get_model("fireworks", "accounts/fireworks/routers/kimi-k3-fast");
    let expected_compat = ModelCompat {
        supports_store: Some(false),
        supports_developer_role: Some(false),
        requires_reasoning_content_on_assistant_messages: Some(true),
        thinking_format: Some(ThinkingFormat::Openai),
        deferred_tools_mode: Some(DeferredToolsMode::Kimi),
        send_session_affinity_headers: Some(true),
        supports_long_cache_retention: Some(false),
        ..Default::default()
    };
    let expected_map = level_map(&[
        (ModelThinkingLevel::Off, None),
        (ModelThinkingLevel::Minimal, None),
        (ModelThinkingLevel::Low, Some("low")),
        (ModelThinkingLevel::Medium, Some("medium")),
        (ModelThinkingLevel::High, Some("high")),
        (ModelThinkingLevel::Xhigh, None),
        (ModelThinkingLevel::Max, Some("max")),
    ]);

    assert_eq!(base.api, "openai-completions");
    assert_eq!(base.base_url, "https://api.fireworks.ai/inference/v1");
    assert_eq!(base.compat, Some(expected_compat.clone()));
    assert_eq!(base.thinking_level_map, Some(expected_map.clone()));
    assert_eq!(fast.api, base.api);
    assert_eq!(fast.base_url, base.base_url);
    assert_eq!(fast.compat, Some(expected_compat));
    assert_eq!(fast.thinking_level_map, Some(expected_map));

    let payload = capture_simple_payload(
        &base,
        SimpleStreamOptions {
            base: StreamOptions {
                base: ProviderRequestOptions {
                    api_key: Some("test-fireworks-key".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            reasoning: Some(ThinkingLevel::Max),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(payload["reasoning_effort"], json!("max"));
}

#[test]
fn resolves_fireworks_api_key_from_the_environment() {
    let env = scoped_env(&[("FIREWORKS_API_KEY", "test-fireworks-key")]);

    assert_eq!(
        find_env_keys("fireworks", Some(&env)),
        Some(vec!["FIREWORKS_API_KEY".to_string()])
    );
    assert_eq!(
        get_env_api_key("fireworks", Some(&env)),
        Some("test-fireworks-key".to_string())
    );
}

// ---------------------------------------------------------------------------
// Together models (together-models.test.ts)
// ---------------------------------------------------------------------------

#[test]
fn registers_kimi_k3_via_openai_compatible_chat_completions_api() {
    let model = get_model("together", "moonshotai/Kimi-K3");

    assert_eq!(model.api, "openai-completions");
    assert_eq!(model.provider, "together");
    assert_eq!(model.base_url, "https://api.together.ai/v1");
    assert!(model.reasoning);
    assert_eq!(
        model.thinking_level_map,
        Some(level_map(&[
            (ModelThinkingLevel::Off, Some("none")),
            (ModelThinkingLevel::Minimal, None),
            (ModelThinkingLevel::Low, Some("low")),
            (ModelThinkingLevel::Medium, None),
            (ModelThinkingLevel::High, Some("high")),
            (ModelThinkingLevel::Xhigh, None),
            (ModelThinkingLevel::Max, Some("max")),
        ]))
    );
    assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
    assert_eq!(model.context_window, 1_048_576);
    assert_eq!(model.max_tokens, 1_048_576);
    assert_eq!(model.cost, cost(3.0, 15.0, 0.3, 0.0));
    assert_eq!(
        model.compat,
        Some(ModelCompat {
            supports_store: Some(false),
            supports_developer_role: Some(false),
            supports_reasoning_effort: Some(false),
            max_tokens_field: Some(MaxTokensField::MaxTokens),
            thinking_format: Some(ThinkingFormat::Together),
            supports_strict_mode: Some(false),
            supports_long_cache_retention: Some(false),
            ..Default::default()
        })
    );
}

#[test]
fn models_together_reasoning_controls_from_the_together_api_surface() {
    let kimi = get_model("together", "moonshotai/Kimi-K3");
    assert_eq!(
        kimi.thinking_level_map,
        Some(level_map(&[
            (ModelThinkingLevel::Off, Some("none")),
            (ModelThinkingLevel::Minimal, None),
            (ModelThinkingLevel::Low, Some("low")),
            (ModelThinkingLevel::Medium, None),
            (ModelThinkingLevel::High, Some("high")),
            (ModelThinkingLevel::Xhigh, None),
            (ModelThinkingLevel::Max, Some("max")),
        ]))
    );
    let kimi_compat = kimi.compat.expect("Kimi-K3 compat");
    assert_eq!(kimi_compat.supports_reasoning_effort, Some(false));
    assert_eq!(kimi_compat.thinking_format, Some(ThinkingFormat::Together));

    let minimax = get_model("together", "MiniMaxAI/MiniMax-M3.1-Flash");
    assert_eq!(
        minimax.thinking_level_map,
        Some(level_map(&[
            (ModelThinkingLevel::Off, None),
            (ModelThinkingLevel::Minimal, None),
            (ModelThinkingLevel::Low, Some("low")),
            (ModelThinkingLevel::Medium, Some("medium")),
            (ModelThinkingLevel::High, Some("high")),
            (ModelThinkingLevel::Xhigh, Some("xhigh")),
            (ModelThinkingLevel::Max, Some("max")),
        ]))
    );
    let minimax_compat = minimax.compat.expect("MiniMax-M3.1-Flash compat");
    assert_eq!(minimax_compat.thinking_format, None);
    assert_eq!(minimax_compat.supports_reasoning_effort, Some(false));
}

#[test]
fn resolves_together_api_key_from_the_environment() {
    let env = scoped_env(&[("TOGETHER_API_KEY", "test-together-key")]);

    assert_eq!(
        find_env_keys("together", Some(&env)),
        Some(vec!["TOGETHER_API_KEY".to_string()])
    );
    assert_eq!(
        get_env_api_key("together", Some(&env)),
        Some("test-together-key".to_string())
    );
}

// ---------------------------------------------------------------------------
// Xiaomi MiMo models (xiaomi-models.test.ts)
// ---------------------------------------------------------------------------

const XIAOMI_PROVIDERS: [&str; 4] = [
    "xiaomi",
    "xiaomi-token-plan-cn",
    "xiaomi-token-plan-ams",
    "xiaomi-token-plan-sgp",
];
const DEPRECATED_MODEL_IDS: [&str; 3] = ["mimo-v2-flash", "mimo-v2-omni", "mimo-v2-pro"];
const REPLACEMENT_MODEL_IDS: [&str; 2] = ["mimo-v2.6-flash", "mimo-v2.6-pro"];

#[test]
fn omits_deprecated_models_from_xiaomi_catalogs() {
    for provider in XIAOMI_PROVIDERS {
        let models = get_models(provider);
        let model_ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        for model_id in DEPRECATED_MODEL_IDS {
            assert!(
                !model_ids.contains(&model_id),
                "{provider} catalog must omit {model_id}"
            );
        }
    }
}

#[test]
fn keeps_replacement_models_on_xiaomi_catalogs() {
    for provider in XIAOMI_PROVIDERS {
        let models = get_models(provider);
        let model_ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        for model_id in REPLACEMENT_MODEL_IDS {
            assert!(
                model_ids.contains(&model_id),
                "{provider} catalog must keep {model_id}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// ZAI Coding Plan models (zai-coding-plan-models.test.ts)
// ---------------------------------------------------------------------------

#[test]
fn exposes_glm_5_4_on_the_china_coding_plan_catalog() {
    let model = get_model("zai-coding-cn", "glm-5.4");

    // The TS `toMatchObject` checks this subset.
    assert_eq!(model.id, "glm-5.4");
    assert_eq!(model.provider, "zai-coding-cn");
    assert_eq!(model.api, "openai-completions");
    assert_eq!(
        model.base_url,
        "https://open.bigmodel.cn/api/coding/paas/v4"
    );
    assert!(model.reasoning);
    assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
    assert_eq!(model.cost, cost(1.4, 4.4, 0.26, 0.0));
    assert_eq!(model.context_window, 1_000_000);
    assert_eq!(model.max_tokens, 131_072);
    let compat = model.compat.expect("glm-5.4 compat");
    assert_eq!(compat.max_tokens_field, Some(MaxTokensField::MaxTokens));
    assert_eq!(compat.thinking_format, Some(ThinkingFormat::Zai));
    assert_eq!(compat.zai_tool_stream, Some(true));
}

#[test]
fn uses_api_equivalent_reference_costs_for_coding_plan_models() {
    for provider in ["zai", "zai-coding-cn"] {
        for model_id in ["glm-5.3", "glm-5.4"] {
            assert_eq!(
                get_model(provider, model_id).cost,
                cost(1.4, 4.4, 0.26, 0.0),
                "{provider} {model_id} cost"
            );
        }
    }
}

#[test]
fn keeps_zero_costs_for_coding_plan_models_without_a_matching_api_price() {
    // The international plan retired `glm-5.2-highspeed`; the China plan's
    // listing in models.dev merely omits it, so the plan keeps the model.
    assert_eq!(
        get_model("zai-coding-cn", "glm-5.2-highspeed").cost,
        cost(0.0, 0.0, 0.0, 0.0)
    );
}

// ---------------------------------------------------------------------------
// Model catalog types (model-catalog-types.test.ts)
// ---------------------------------------------------------------------------

#[test]
fn routes_github_copilot_grok_4_5_through_the_responses_api() {
    // The `expectTypeOf` assertions (including the whole
    // "derives model API, ID, and provider literals" case over XAI_MODELS)
    // are compile-time TypeScript type-level checks with no runtime
    // behavior; only this runtime assertion is portable.
    let model = get_model("github-copilot", "grok-4.5");
    assert_eq!(model.api, "openai-responses");
}

// ---------------------------------------------------------------------------
// OpenRouter Anthropic cache control metadata
// (openrouter-cache-control-models.test.ts)
// ---------------------------------------------------------------------------

#[test]
fn enables_cache_control_for_anthropic_latest_models() {
    let model_ids = [
        "~anthropic/claude-fable-latest",
        "~anthropic/claude-haiku-latest",
        "~anthropic/claude-opus-latest",
        "~anthropic/claude-sonnet-latest",
    ];

    for model_id in model_ids {
        let model = get_model("openrouter", model_id);
        assert_eq!(
            model.compat.and_then(|compat| compat.cache_control_format),
            Some(CacheControlFormat::Anthropic),
            "{model_id} cacheControlFormat"
        );
    }
}

// ---------------------------------------------------------------------------
// Generated model data validation (model-data-validation.test.ts)
//
// The TS suite exercises `scripts/model-data.ts` (the codegen helper that
// reads the per-provider API-grouped JSON shards from disk and checks the
// manifest hashes/schema stamps). The Rust port embeds the generated output
// directly (`src/ai/data/models.generated.json`), so the dir-reading,
// manifest-hash, and generation-stamp mechanics are TypeScript
// codegen-script concerns with no Rust counterpart (N/A). The port keeps the
// validation intent as integrity checks over the embedded catalog.
// ---------------------------------------------------------------------------

fn raw_catalog_models() -> serde_json::Map<String, Value> {
    let raw: Value =
        serde_json::from_str(include_str!("../../src/ai/data/models.generated.json")).unwrap();
    raw["models"].as_object().expect("models object").clone()
}

/// The API group keys the generator emits (the group names of the
/// TypeScript per-provider data shards).
const GENERATED_API_GROUPS: [&str; 9] = [
    "anthropic-messages",
    "azure-openai-responses",
    "bedrock-converse-stream",
    "google-generative-ai",
    "google-vertex",
    "mistral-conversations",
    "openai-codex-responses",
    "openai-completions",
    "openai-responses",
];

/// Port of the "rejects duplicate model IDs across API groups" intent: every
/// model id belongs to exactly one API group per provider.
#[test]
fn embedded_catalog_keeps_each_model_in_a_single_api_group() {
    let models = raw_catalog_models();
    assert!(!models.is_empty(), "contains generated model data");

    for (provider, entries) in &models {
        let models_of_provider = entries.as_object().expect("provider entries object");
        assert!(
            !models_of_provider.is_empty(),
            "{provider} contains no generated model data"
        );
        let mut id_apis: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (model_id, model) in models_of_provider {
            id_apis
                .entry(model_id)
                .or_default()
                .insert(model["api"].as_str().expect("api string"));
        }
        for (model_id, apis) in id_apis {
            assert_eq!(
                apis.len(),
                1,
                "{provider}/{model_id} appears in more than one API group"
            );
        }
    }
}

/// Port of the "rejects a wrong model id/provider/api" intent
/// (`validateModelValue`): every model matches its group keys and the value
/// shape the generator guarantees.
#[test]
fn embedded_catalog_models_match_their_group() {
    let models = raw_catalog_models();

    for (provider, entries) in &models {
        for (model_id, model) in entries.as_object().expect("provider entries object") {
            let label = format!("{provider}/{model_id}");
            assert!(model.is_object(), "{label} must be an object");
            assert_eq!(
                model.get("id").and_then(Value::as_str),
                Some(model_id.as_str()),
                "{label} has id {:?}, expected {model_id:?}",
                model.get("id")
            );
            assert_eq!(
                model.get("provider").and_then(Value::as_str),
                Some(provider.as_str()),
                "{label} has provider {:?}, expected {provider:?}",
                model.get("provider")
            );
            let api = model.get("api").and_then(Value::as_str);
            assert!(
                GENERATED_API_GROUPS.contains(&api.unwrap_or_default()),
                "{label} has api {api:?}, which is not a generated API group"
            );

            let name = model.get("name").and_then(Value::as_str);
            assert!(
                name.is_some_and(|name| !name.is_empty()),
                "{label} has no model name"
            );
            assert!(
                model.get("baseUrl").and_then(Value::as_str).is_some(),
                "{label} has no baseUrl string"
            );
            assert!(
                model.get("reasoning").and_then(Value::as_bool).is_some(),
                "{label} has no reasoning boolean"
            );
            let input = model.get("input").and_then(Value::as_array);
            assert!(
                input.is_some_and(|input| {
                    !input.is_empty()
                        && input
                            .iter()
                            .all(|entry| entry == &json!("text") || entry == &json!("image"))
                }),
                "{label} has invalid input modalities"
            );
            let context_window = model.get("contextWindow").and_then(Value::as_f64);
            assert!(
                context_window.is_some_and(|value| value.is_finite() && value > 0.0),
                "{label} has invalid contextWindow"
            );
            let max_tokens = model.get("maxTokens").and_then(Value::as_f64);
            assert!(
                max_tokens.is_some_and(|value| value.is_finite() && value > 0.0),
                "{label} has invalid maxTokens"
            );
            let cost = model.get("cost").and_then(Value::as_object);
            assert!(cost.is_some(), "{label} has invalid cost metadata");
            for field in ["input", "output", "cacheRead", "cacheWrite"] {
                assert!(
                    cost.and_then(|cost| cost.get(field))
                        .and_then(Value::as_f64)
                        .is_some_and(f64::is_finite),
                    "{label} has invalid cost.{field}"
                );
            }
        }
    }

    // The whole embedded file also parses into the typed catalog (unknown
    // api/group values would fail deserialization).
    let typed = holt_core::ai::models_generated::models();
    for (provider, entries) in &models {
        let typed_entries = typed
            .get(provider)
            .unwrap_or_else(|| panic!("provider {provider} missing from the typed catalog"));
        let entries = entries.as_object().expect("provider entries object");
        assert_eq!(typed_entries.len(), entries.len());
    }
}

#[test]
fn embedded_catalog_excludes_realtime_models() {
    for (provider, model_id) in [
        ("google", "gemini-3.1-flash-live-preview"),
        ("vercel-ai-gateway", "google/gemini-3.8-live"),
        (
            "vercel-ai-gateway",
            "google/gemini-3.8-live-extended-thinking",
        ),
        ("vercel-ai-gateway", "openai/gpt-realtime-1.5"),
        ("vercel-ai-gateway", "openai/gpt-realtime-2"),
        ("vercel-ai-gateway", "openai/gpt-realtime-2.1"),
        ("vercel-ai-gateway", "openai/gpt-realtime-mini"),
        // Realtime on another provider's source row; their own lists nothing.
        ("azure-openai-responses", "gpt-realtime-2.1"),
        ("openai", "gpt-realtime-2.1"),
    ] {
        assert!(
            !get_models(provider)
                .iter()
                .any(|model| model.id == model_id),
            "realtime model {provider}/{model_id} must not use a chat transport"
        );
    }
}

#[test]
fn openrouter_catalog_drops_only_the_retired_openai_batch_routes() {
    let models = get_models("openrouter");
    for id in [
        "openai/gpt-5:batch",
        "openai/gpt-5-pro:batch",
        "openai/gpt-5-mini:batch",
        "openai/gpt-5-nano:batch",
        "openai/o3:batch",
    ] {
        assert!(
            models.iter().all(|model| model.id != id),
            "retired batch route {id} must have left the catalog"
        );
    }
    // Another vendor's batch route and OpenAI's direct chat route are unaffected.
    get_model("openrouter", "google/gemini-2.5-flash-lite:batch");
    get_model("openai", "gpt-6.2-astra");
}

#[test]
fn gpt_6_3_astra_catalog_uses_provider_specific_routes_and_reference_rates() {
    for (provider, prefix) in [("openai", ""), ("opencode", ""), ("openrouter", "openai/")] {
        let model = get_model(provider, &format!("{prefix}gpt-6.3-astra"));
        let sibling = get_model(provider, &format!("{prefix}gpt-6.2-astra"));
        assert_eq!(model.api, sibling.api);
        assert_eq!(model.base_url, sibling.base_url);
        assert_eq!(model.context_window, 1_050_000);
        assert_eq!(model.max_tokens, 128_000);
        assert_eq!(model.cost.rates, cost(8.0, 40.0, 0.4, 10.0).rates);
        let tiers = model.cost.tiers.as_deref().unwrap();
        assert_eq!(tiers.len(), 1);
        assert_eq!(tiers[0].input_tokens_above, 272_000);
        assert_eq!(tiers[0].rates, cost(16.0, 60.0, 0.8, 20.0).rates);
    }
}

#[test]
fn vercel_gpt_6_3_astra_prices_long_context_starting_at_272001_tokens() {
    for (id, base, long) in [
        (
            "openai/gpt-6.3-astra",
            cost(8.0, 40.0, 0.4, 10.0).rates,
            cost(16.0, 60.0, 0.8, 20.0).rates,
        ),
        (
            "openai/gpt-6.3-astra-fast",
            cost(16.0, 80.0, 0.8, 20.0).rates,
            cost(32.0, 120.0, 1.6, 40.0).rates,
        ),
    ] {
        let model = get_model("vercel-ai-gateway", id);
        assert_eq!(model.context_window, 1_050_000);
        assert_eq!(model.max_tokens, 128_000);
        assert_eq!(model.cost.rates, base);
        let tiers = model.cost.tiers.as_deref().expect("long-context rate");
        assert_eq!(tiers.len(), 1);
        assert_eq!(tiers[0].rates, long);

        for (input, rate) in [(272_000, base.input.0), (272_001, long.input.0)] {
            let mut usage = Usage {
                input,
                ..Default::default()
            };
            let actual = calculate_cost(&model, &mut usage).input.0;
            let expected = rate * input as f64 / 1_000_000.0;
            assert!((actual - expected).abs() < 1e-9, "{id} at {input} tokens");
        }
    }
}

#[tokio::test]
async fn vercel_gpt_6_3_astra_sends_distinct_high_reasoning_efforts() {
    let models = builtin_models(Default::default());
    let provider = models
        .get_provider("vercel-ai-gateway")
        .expect("registered Vercel provider");
    for id in ["openai/gpt-6.3-astra", "openai/gpt-6.3-astra-fast"] {
        let model = get_model("vercel-ai-gateway", id);
        for (level, effort) in [
            (ThinkingLevel::High, "high"),
            (ThinkingLevel::Xhigh, "xhigh"),
            (ThinkingLevel::Max, "max"),
        ] {
            let fetch = Arc::new(RecordingFetch::new(String::new()));
            let options = SimpleStreamOptions {
                reasoning: Some(level),
                base: StreamOptions {
                    base: ProviderRequestOptions {
                        api_key: Some("test-key".to_string()),
                        fetch: Some(fetch.clone()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            };
            provider
                .stream_simple(&model, &test_context(), Some(&options))
                .result()
                .await;
            let request = fetch.request();
            assert_eq!(request.url, "https://ai-gateway.vercel.sh/v1/responses");
            let HttpBody::Json(payload) = request.body else {
                panic!("expected JSON body");
            };
            assert_eq!(payload["model"], id);
            assert_eq!(payload["reasoning"]["effort"], effort);
        }
    }
}

#[test]
fn embedded_catalog_drops_retired_models() {
    // Deprecated on the source's row, or unlisted where the source's listing
    // is the provider's own catalog.
    for (provider, model_id) in [
        ("openai", "gpt-4"),
        ("openai", "gpt-4o"),
        ("anthropic", "claude-sonnet-4-5"),
        ("google", "gemini-2.5-pro"),
        ("moonshotai", "kimi-k2.6"),
        ("opencode", "claude-sonnet-4-5"),
        ("opencode", "kimi-k2.7-code"),
        ("opencode-go", "hy3"),
        ("opencode-go", "hy4-preview"),
        (
            "amazon-bedrock",
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
        ),
    ] {
        assert!(
            get_models(provider)
                .iter()
                .all(|model| model.id != model_id),
            "retired model {provider}/{model_id} must have left the catalog"
        );
    }
    // A moving alias the source lists under `google` only.
    assert!(
        get_models("google-vertex")
            .iter()
            .any(|model| model.id == "gemini-flash-latest")
    );
}

#[test]
fn embedded_catalog_prices_explicitly_free_variants_as_zero() {
    for (provider, model_id) in [
        ("opencode", "deepseek-v4.1-flash-free"),
        ("opencode", "nemotron-3.5-super-vl-free"),
        ("openrouter", "baidu/ernie-5.5-flash-preview:free"),
        ("openrouter", "particle-ai/particle-1:free"),
        ("vercel-ai-gateway", "nvidia/nemotron-3.5-lightning-free"),
    ] {
        assert_eq!(
            get_model(provider, model_id).cost,
            cost(0.0, 0.0, 0.0, 0.0),
            "{provider}/{model_id}"
        );
    }
}

/// The refresh carries models.dev's tiered prices into the catalog: a row
/// whose source prices a long context higher says so, and the usage cost
/// reads it. Every number comes off the catalog's own row.
#[test]
fn embedded_catalog_carries_the_source_s_tiered_prices() {
    let model = get_model("anthropic", "claude-haiku-5-5");
    let tier = model
        .cost
        .tiers
        .as_ref()
        .and_then(|tiers| tiers.first())
        .expect("the source prices Haiku 5.5 higher over a long context");
    assert!(tier.rates.input.0 > model.cost.rates.input.0);
    let threshold = tier.input_tokens_above;
    assert!(threshold < model.context_window);

    let input_cost = |input: u64| {
        let mut usage = holt_core::ai::types::Usage {
            input,
            ..Default::default()
        };
        holt_core::ai::models::calculate_cost(&model, &mut usage)
            .input
            .0
    };
    let base = model.cost.rates.input.0 * threshold as f64 / 1_000_000.0;
    assert!((input_cost(threshold) - base).abs() < 1e-9);
    let over = tier.rates.input.0 * (threshold + 1) as f64 / 1_000_000.0;
    assert!((input_cost(threshold + 1) - over).abs() < 1e-9);

    // The refresh filled the rows that had none; these three providers
    // carried none but OpenAI's before it.
    let tiered = ["anthropic", "amazon-bedrock", "openai"]
        .into_iter()
        .flat_map(get_models)
        .filter(|model| {
            model
                .cost
                .tiers
                .as_ref()
                .is_some_and(|tiers| !tiers.is_empty())
        })
        .count();
    assert!(tiered >= 40, "rows priced by context size: {tiered}");
}

/// models.dev omits `cache_write` from these tiers because it is unchanged
/// from the base rate; the generated tier must carry that base rate, not
/// zero — nor the base a moving alias has left: `~google/gemini-pro-latest`
/// was priced onto a dearer model, and its tier's cache write moved with it.
#[test]
fn embedded_catalog_tiers_inherit_an_omitted_cache_write_rate() {
    for (model_id, cache_write) in [
        ("google/gemini-3.1-pro-preview", 0.375),
        ("google/gemini-3.1-pro-preview-customtools", 0.375),
        ("~google/gemini-pro-latest", 0.375),
    ] {
        let model = get_model("openrouter", model_id);
        assert_eq!(model.cost.rates.cache_write.0, cache_write, "{model_id}");
        let tier = model
            .cost
            .tiers
            .as_ref()
            .and_then(|tiers| tiers.first())
            .unwrap_or_else(|| panic!("missing long-context tier for {model_id}"));
        assert_eq!(tier.rates.cache_write.0, cache_write, "{model_id}");
    }
}

/// Port of the exact generated allowlist assertions (`assertExactModelIds`):
/// the pinned id sets for representative providers, updated with every
/// `scripts/update-model-catalog.py` run so an id-set change is explicit.
#[test]
fn embedded_catalog_matches_exact_generated_allowlists() {
    let allowlists = [
        (
            "qwen-token-plan-individual",
            vec![
                "deepseek-v4-flash-0731",
                "deepseek-v4-pro",
                "deepseek-v4-pro-0813",
                "deepseek-v4.1-flash",
                "deepseek-v4.1-flash-1017",
                "deepseek-v4.1-flash-1214",
                "glm-5.2",
                "glm-5.3",
                "glm-5.4",
                "qwen3.6-flash",
                "qwen3.7-max",
                "qwen3.7-plus",
                "qwen3.8-flash",
                "qwen3.8-max",
                "qwen4-max",
            ],
        ),
        (
            "xiaomi",
            vec![
                "mimo-v2.6-flash",
                "mimo-v2.6-pro",
                "mimo-v2.6-pro-ultraspeed",
            ],
        ),
        (
            "zai-coding-cn",
            vec![
                "glm-4.7",
                "glm-5-turbo",
                "glm-5.1",
                "glm-5.2",
                "glm-5.2-highspeed",
                "glm-5.3",
                "glm-5.3-flash",
                "glm-5.4",
                "glm-5v-turbo",
            ],
        ),
    ];

    let models = raw_catalog_models();
    for (provider, expected) in allowlists {
        let entries = models
            .get(provider)
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("missing generated provider {provider}"));
        let actual: BTreeSet<&str> = entries.keys().map(String::as_str).collect();
        let expected: BTreeSet<&str> = expected.into_iter().collect();
        let missing: Vec<&str> = expected.difference(&actual).copied().collect();
        let extra: Vec<&str> = actual.difference(&expected).copied().collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{provider} model IDs do not match (missing: {missing:?}; extra: {extra:?})"
        );
    }
}

#[test]
fn refreshed_routes_keep_their_verified_protocols_and_caps() {
    for (provider, id, api, max_tokens) in [
        (
            "google",
            "gemini-3.1-flash-lite",
            "google-generative-ai",
            65_536,
        ),
        (
            "openrouter",
            "google/gemini-helium",
            "openai-completions",
            65_536,
        ),
        (
            "openrouter",
            "deepseek/deepseek-v4.1-flash-1214:tee",
            "openai-completions",
            393_216,
        ),
        ("opencode", "muse-ember-1.1", "openai-responses", 270_000),
        (
            "baseten",
            "deepseek-ai/DeepSeek-V4.1-Flash-1214-Fast",
            "openai-completions",
            262_144,
        ),
        (
            "vercel-ai-gateway",
            "deepseek/deepseek-v4.1-flash-1214-fast",
            "anthropic-messages",
            262_144,
        ),
    ] {
        let model = get_model(provider, id);
        assert_eq!(model.api, api, "{provider}/{id}");
        assert_eq!(model.context_window, 1_048_576, "{provider}/{id}");
        assert_eq!(model.max_tokens, max_tokens, "{provider}/{id}");
        assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
    }

    let helium = get_model("openrouter", "google/gemini-helium");
    assert_eq!(
        get_supported_thinking_levels(&helium),
        vec![
            ModelThinkingLevel::Minimal,
            ModelThinkingLevel::Low,
            ModelThinkingLevel::Medium,
            ModelThinkingLevel::High,
            ModelThinkingLevel::Xhigh,
        ]
    );
    assert_eq!(
        get_model("opencode", "muse-ember-1.1").base_url,
        "https://opencode.ai/inference/openai/v1"
    );
}

#[test]
fn openrouter_catalog_bounds_new_tool_routes_to_their_live_limits() {
    use ModelThinkingLevel::{High, Low, Max, Medium, Off, Xhigh};

    for (id, context, output, levels) in [
        (
            "prime-intellect/intellect-4",
            1_048_576,
            131_072,
            vec![Low, High, Max],
        ),
        (
            "prime-intellect/intellect-4:free",
            1_048_576,
            131_072,
            vec![Low, High, Max],
        ),
        (
            "meta/muse-glimmer-1.5",
            1_048_576,
            943_718,
            vec![Low, Medium, High, Xhigh],
        ),
        (
            "mistralai/mistral-medium-3-5",
            262_144,
            209_715,
            vec![Off, High],
        ),
        (
            "moonshotai/kimi-k3:tee",
            1_048_576,
            65_535,
            vec![Off, Low, High, Max],
        ),
    ] {
        let model = get_model("openrouter", id);
        assert_eq!(model.api, "openai-completions", "{id}");
        assert_eq!(model.context_window, context, "{id}");
        assert_eq!(model.max_tokens, output, "{id}");
        assert_eq!(get_supported_thinking_levels(&model), levels, "{id}");
    }

    assert_eq!(
        get_model("openrouter", "prime-intellect/intellect-4:free").cost,
        cost(0.0, 0.0, 0.0, 0.0)
    );
}

#[test]
fn baseten_1214_reference_uses_the_standard_model_api_tariff() {
    assert_eq!(
        get_model("baseten", "deepseek-ai/DeepSeek-V4.1-Flash-1214").cost,
        cost(0.25, 1.0, 0.005, 0.0)
    );
}

#[test]
fn embedded_copilot_catalog_drops_confirmed_retirements() {
    let models = get_models("github-copilot");
    for id in [
        "claude-fable-5",
        "claude-opus-4.7",
        "gemini-3.5-flash",
        "gemini-3.6-flash",
        "gemini-3.7-flash",
        "gemini-3.8-flash",
        "gemini-4-argon",
        "gpt-5-mini",
        "gpt-5.4",
        "gpt-5.4-mini",
        "gpt-5.5",
        "gpt-5.6-terra",
        "grok-4.6",
        "kimi-k2.7-code",
        "kimi-k3",
        "mai-code-1.1-flash",
    ] {
        assert!(models.iter().all(|model| model.id != id), "{id}");
    }
    // The published Fable ZDR exception covers 5.1 and 5.2, not Fable 5.
    // Preserve the annual plans, the runtime fallback, and separate MAI IDs.
    for id in [
        "claude-fable-5.1",
        "claude-fable-5.2",
        "claude-haiku-4.5",
        "claude-opus-4.8",
        "claude-sonnet-4.6",
        "claude-opus-5",
        "mai-code-1-flash-picker",
        "mai-code-2-flash",
    ] {
        assert!(models.iter().any(|model| model.id == id), "{id}");
    }
}

#[test]
fn token_plan_refresh_keeps_team_only_kimi_out_of_personal_edition() {
    for provider in [
        "qwen-token-plan",
        "qwen-token-plan-cn",
        "qwen-token-plan-individual",
    ] {
        let qwen = get_model(provider, "qwen4-max");
        assert_eq!(qwen.context_window, 1_000_000);
        assert_eq!(qwen.max_tokens, 262_144);
        assert_eq!(qwen.base_url, get_model(provider, "qwen3.8-max").base_url);
        assert_eq!(get_model(provider, "glm-5.4").max_tokens, 131_072);
    }
    for provider in ["qwen-token-plan", "qwen-token-plan-cn"] {
        assert!(
            get_models(provider)
                .iter()
                .any(|model| model.id == "kimi-k3.1-pro")
        );
    }
    assert!(
        !get_models("qwen-token-plan-individual")
            .iter()
            .any(|model| model.id == "kimi-k3.1-pro")
    );
}

#[test]
fn verified_catalog_refresh_preserves_provider_specific_facts() {
    assert_eq!(
        get_model("together", "zai-org/GLM-5.3").cost,
        cost(1.26, 3.96, 0.234, 0.0)
    );
    assert_eq!(
        get_model("openrouter", "deepseek/deepseek-v4.1-flash").max_tokens,
        393_216
    );
    for provider in [
        "xiaomi-token-plan-ams",
        "xiaomi-token-plan-cn",
        "xiaomi-token-plan-sgp",
    ] {
        let ultra = get_model(provider, "mimo-v2.6-pro-ultraspeed");
        assert_eq!(ultra.max_tokens, 131_072);
        assert_eq!(
            ultra.base_url,
            get_model(provider, "mimo-v2.6-pro").base_url
        );
    }
}

#[test]
fn codex_catalog_replaces_chatgpt_sign_in_retirements() {
    let models = get_models("openai-codex");
    for retired in ["gpt-5.3-codex-spark", "gpt-5.4", "gpt-5.4-mini", "gpt-5.5"] {
        assert!(!models.iter().any(|model| model.id == retired));
    }
    for (id, window) in [("gpt-6.2-astra", 272_000), ("gpt-6.2-sol", 500_000)] {
        let model = get_model("openai-codex", id);
        assert_eq!(model.context_window, window);
        assert_eq!(model.api, "openai-codex-responses");
    }
    assert!(get_model("openai", "gpt-5.5").reasoning);
}

#[test]
fn zen_minimax_and_vercel_glimmer_use_gateway_specific_caps_and_effort() {
    use ModelThinkingLevel::{High, Low, Max, Medium, Xhigh};

    for (provider, id, api, url, context, output, levels) in [
        (
            "opencode",
            "minimax-m3.1-flash",
            "openai-completions",
            "https://opencode.ai/inference/openai/v1",
            1_000_000,
            524_288,
            vec![Low, Medium, High, Xhigh, Max],
        ),
        (
            "vercel-ai-gateway",
            "meta/muse-glimmer-1.5",
            "openai-responses",
            "https://ai-gateway.vercel.sh/v1",
            1_048_576,
            1_048_576,
            vec![Low, Medium, High, Xhigh],
        ),
    ] {
        let model = get_model(provider, id);
        assert_eq!(model.api, api, "{provider}/{id}");
        assert_eq!(model.base_url, url, "{provider}/{id}");
        assert_eq!(model.context_window, context, "{provider}/{id}");
        assert_eq!(model.max_tokens, output, "{provider}/{id}");
        assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
        assert_eq!(
            get_supported_thinking_levels(&model),
            levels,
            "{provider}/{id}"
        );
    }
}

#[test]
fn opencode_go_catalog_omits_confirmed_retired_or_zen_only_ids() {
    let models = get_models("opencode-go");
    for id in [
        "deepseek-v4-flash",
        "glm-5.1",
        "kimi-k2.7-code",
        "muse-ember-1.1-free",
        "muse-spark-1.2-contributor",
        "muse-spark-1.3-contributor",
    ] {
        assert!(models.iter().all(|model| model.id != id), "{id}");
    }
    for id in [
        "deepseek-v4.1-flash",
        "glm-5.3",
        "kimi-k3",
        "muse-ember-1.1",
    ] {
        assert!(models.iter().any(|model| model.id == id), "{id}");
    }
}

#[test]
fn claude_5_6_routes_use_always_on_adaptive_reasoning() {
    use ModelThinkingLevel::{High, Low, Max, Medium, Xhigh};
    for variant in ["opus", "sonnet"] {
        for (provider, id, base_url) in [
            (
                "anthropic",
                format!("claude-{variant}-5-6"),
                "https://api.anthropic.com",
            ),
            (
                "opencode",
                format!("claude-{variant}-5-6"),
                "https://opencode.ai/inference/anthropic",
            ),
            (
                "openrouter",
                format!("anthropic/claude-{variant}-5.6"),
                "https://openrouter.ai/api",
            ),
            (
                "vercel-ai-gateway",
                format!("anthropic/claude-{variant}-5.6"),
                "https://ai-gateway.vercel.sh",
            ),
        ] {
            let model = get_model(provider, &id);
            assert_eq!(model.api, "anthropic-messages", "{provider}/{id}");
            assert_eq!(model.base_url, base_url, "{provider}/{id}");
            assert_eq!(model.context_window, 1_000_000, "{provider}/{id}");
            assert_eq!(model.max_tokens, 128_000, "{provider}/{id}");
            assert_eq!(
                get_supported_thinking_levels(&model),
                vec![Low, Medium, High, Xhigh, Max]
            );
            assert!(
                model
                    .compat
                    .as_ref()
                    .is_some_and(|c| c.force_adaptive_thinking == Some(true))
            );
        }
    }
}

#[test]
fn new_openrouter_routes_pin_their_exact_endpoint_limits() {
    for (id, context, output) in [
        ("moonshotai/kimi-k3.1-pro:tee", 1_048_576, 943_718),
        ("thinkingmachines/inkling-2-small:tee", 524_288, 471_859),
        ("z-ai/glm-5.3:tee", 1_048_576, 943_718),
        ("subquadratic/subq-savant-1.5", 4_194_304, 32_768),
    ] {
        let model = get_model("openrouter", id);
        assert_eq!(model.api, "openai-completions", "{id}");
        assert_eq!(model.context_window, context, "{id}");
        assert_eq!(model.max_tokens, output, "{id}");
    }
}

#[test]
fn kimi_flash_routes_keep_their_provider_specific_api_and_always_on_effort() {
    use ModelThinkingLevel::{High, Low, Max};
    for (provider, id, api, url) in [
        (
            "kimi-coding",
            "k3.2-flash",
            "anthropic-messages",
            "https://api.kimi.com/coding",
        ),
        (
            "opencode-go",
            "kimi-k3.2-flash",
            "openai-completions",
            "https://opencode.ai/inference/go/openai/v1",
        ),
    ] {
        let model = get_model(provider, id);
        assert_eq!(model.api, api);
        assert_eq!(model.base_url, url);
        assert_eq!(model.context_window, 1_048_576);
        assert_eq!(model.max_tokens, 1_048_576);
        assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
        assert_eq!(get_supported_thinking_levels(&model), vec![Low, High, Max]);
    }
}

#[test]
fn together_flash_snapshots_use_the_published_serverless_context_and_dialect() {
    for id in [
        "deepseek-ai/DeepSeek-V4.1-Flash-1017-spot",
        "deepseek-ai/DeepSeek-V4.1-Flash-1214",
        "deepseek-ai/DeepSeek-V4.1-Flash-1214-fast",
    ] {
        let model = get_model("together", id);
        assert_eq!(model.api, "openai-completions");
        assert_eq!(model.base_url, "https://api.together.ai/v1");
        assert_eq!(model.context_window, 1_000_000);
        assert_eq!(model.max_tokens, 384_000);
        let compat = model.compat.expect("Together compatibility");
        assert_eq!(compat.thinking_format, Some(ThinkingFormat::Together));
        assert_eq!(compat.supports_reasoning_effort, Some(false));
    }
}

#[test]
fn restored_openrouter_routes_use_conservative_tool_capable_limits() {
    for (id, context, output) in [
        ("qwen/qwen3.5-9b", 262_144, 40_960),
        ("openai/gpt-5-mini", 400_000, 128_000),
    ] {
        let model = get_model("openrouter", id);
        assert_eq!(model.api, "openai-completions");
        assert_eq!(model.context_window, context);
        assert_eq!(model.max_tokens, output);
    }
}

#[tokio::test]
async fn kimi_flash_on_go_sends_its_exact_chat_route_effort_and_session_header() {
    let model = get_model("opencode-go", "kimi-k3.2-flash");
    let fetch = Arc::new(RecordingFetch::new(chunk_events(&[ok_chunk()])));
    let options = SimpleStreamOptions {
        reasoning: Some(ThinkingLevel::High),
        base: StreamOptions {
            session_id: Some("kimi-flash-test".to_string()),
            base: ProviderRequestOptions {
                api_key: Some("test-key".to_string()),
                fetch: Some(fetch.clone()),
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    stream_simple(&model, &test_context(), Some(&options))
        .result()
        .await;
    let request = fetch.request();
    assert_eq!(
        request.url,
        "https://opencode.ai/inference/go/openai/v1/chat/completions"
    );
    assert!(request.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("x-opencode-session") && value == "kimi-flash-test"
    }));
    let HttpBody::Json(payload) = request.body else {
        panic!("expected JSON body");
    };
    assert_eq!(payload["model"], "kimi-k3.2-flash");
    assert_eq!(payload["reasoning_effort"], "high");
}

#[test]
fn huggingface_1214_uses_safe_bounds_for_unpinned_tool_capable_routes() {
    let model = get_model("huggingface", "deepseek-ai/DeepSeek-V4.1-Flash-1214");
    assert_eq!(model.api, "openai-completions");
    assert_eq!(model.base_url, "https://router.huggingface.co/v1");
    assert_eq!(model.context_window, 1_000_000);
    assert_eq!(model.max_tokens, 32_768);
    assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
}

#[test]
fn go_catalog_drops_routes_no_longer_offered_without_touching_other_plans() {
    for id in [
        "deepseek-v4-flash-vision-exp",
        "grok-4.6",
        "hy4-flash-free",
        "kimi-k2.6",
        "omen-alpha",
        "qwen3.6-plus",
        "qwen3.7-max",
    ] {
        assert!(get_models("opencode-go").iter().all(|model| model.id != id));
    }
    get_model("opencode-go", "hy4-flash");
    get_model("opencode", "grok-4.6");
    get_model("qwen-token-plan", "qwen3.7-max");
}

#[test]
fn bedrock_claude_5_6_uses_only_published_us_and_global_profiles() {
    use ModelThinkingLevel::{High, Low, Max, Medium, Xhigh};
    for variant in ["opus", "sonnet"] {
        for scope in ["global", "us"] {
            let id = format!("{scope}.anthropic.claude-{variant}-5-6");
            let model = get_model("amazon-bedrock", &id);
            assert_eq!(model.api, "bedrock-converse-stream");
            assert_eq!(
                model.base_url,
                "https://bedrock-runtime.us-east-1.amazonaws.com"
            );
            assert_eq!(model.context_window, 1_000_000);
            assert_eq!(model.max_tokens, 128_000);
            assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
            assert_eq!(
                get_supported_thinking_levels(&model),
                vec![Low, Medium, High, Xhigh, Max]
            );
        }
    }
}

#[test]
fn huggingface_new_routes_use_conservative_live_tool_capable_limits() {
    for (id, context, output) in [
        ("deepseek-ai/DeepSeek-V3.2", 131_072, 32_768),
        ("PrimeIntellect/INTELLECT-4", 1_048_576, 131_072),
        ("zai-org/GLM-5.4", 1_048_576, 131_072),
        ("meta-models/Muse-Glimmer-1.5-30B", 262_144, 32_768),
        ("meta-models/Muse-Glimmer-30B", 131_072, 16_384),
        ("meta-models/Muse-Spark-Open-816B-A42B", 1_000_000, 262_144),
        ("RadixArk/DaisyRose-27B", 262_144, 235_929),
        ("ibm-granite/granite-4.2-8b", 131_072, 117_964),
        ("mistralai/Mistral-Large-4-1T-A52B", 1_048_576, 262_144),
        (
            "mistralai/NemoChonk-Flash-422B-A24B-Preview",
            1_048_576,
            262_144,
        ),
        (
            "mistralai/NemoChonk-Nano-95B-A7B-Preview",
            1_048_576,
            262_144,
        ),
    ] {
        let model = get_model("huggingface", id);
        assert_eq!(model.api, "openai-completions", "{id}");
        assert_eq!(model.base_url, "https://router.huggingface.co/v1", "{id}");
        assert_eq!(model.context_window, context, "{id}");
        assert_eq!(model.max_tokens, output, "{id}");
    }
    let glm = get_model("huggingface", "zai-org/GLM-5.4");
    assert_eq!(
        get_supported_thinking_levels(&glm),
        vec![
            ModelThinkingLevel::Low,
            ModelThinkingLevel::High,
            ModelThinkingLevel::Max
        ]
    );
}

#[tokio::test]
async fn new_opencode_chat_routes_use_the_exact_endpoint_and_effort() {
    for (provider, id, url, context, output) in [
        (
            "opencode",
            "hy4",
            "https://opencode.ai/inference/openai/v1",
            1_048_576,
            65_536,
        ),
        (
            "opencode",
            "qwen3.8-max",
            "https://opencode.ai/inference/openai/v1",
            262_144,
            131_072,
        ),
        (
            "opencode",
            "amazon-ergo-1.0",
            "https://opencode.ai/inference/openai/v1",
            1_048_576,
            131_072,
        ),
        (
            "opencode-go",
            "step-5",
            "https://opencode.ai/inference/go/openai/v1",
            1_000_000,
            65_536,
        ),
    ] {
        let model = get_model(provider, id);
        assert_eq!(model.api, "openai-completions");
        assert_eq!(model.base_url, url);
        assert_eq!(model.context_window, context);
        assert_eq!(model.max_tokens, output);
        let fetch = Arc::new(RecordingFetch::new(chunk_events(&[ok_chunk()])));
        let options = SimpleStreamOptions {
            reasoning: Some(ThinkingLevel::Low),
            base: StreamOptions {
                session_id: Some("catalog-route-test".to_string()),
                base: ProviderRequestOptions {
                    api_key: Some("test-key".to_string()),
                    fetch: Some(fetch.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        stream_simple(&model, &test_context(), Some(&options))
            .result()
            .await;
        let request = fetch.request();
        assert_eq!(request.url, format!("{url}/chat/completions"));
        if provider == "opencode-go" {
            assert!(request.headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("x-opencode-session") && value == "catalog-route-test"
            }));
        }
        let HttpBody::Json(body) = request.body else {
            panic!("expected JSON payload")
        };
        assert_eq!(body["model"], id);
        // Hy4 only offers high or off; low is clamped to high.
        assert_eq!(
            body["reasoning_effort"],
            if id == "hy4" { "high" } else { "low" }
        );
    }
}

#[test]
fn go_haiku_5_5_has_the_published_adaptive_messages_route_and_tier() {
    let go = get_model("opencode-go", "claude-haiku-5-5");
    let zen = get_model("opencode", "claude-haiku-5-5");
    assert_eq!(go.api, "anthropic-messages");
    assert_eq!(go.base_url, "https://opencode.ai/inference/go/anthropic");
    assert_eq!(go.context_window, 1_000_000);
    assert_eq!(go.max_tokens, 128_000);
    assert_eq!(go.cost, zen.cost);
    assert_eq!(
        get_supported_thinking_levels(&go),
        get_supported_thinking_levels(&zen)
    );
    assert!(
        go.compat
            .as_ref()
            .is_some_and(|compat| compat.force_adaptive_thinking == Some(true))
    );
}

#[test]
fn minimax_deepseek_flash_is_the_documented_third_party_alias_in_both_regions() {
    use ModelThinkingLevel::{High, Low, Max, Medium, Off, Xhigh};
    for (provider, url) in [
        ("minimax", "https://api.minimax.io/anthropic"),
        ("minimax-cn", "https://api.minimaxi.com/anthropic"),
    ] {
        let model = get_model(provider, "DeepSeek-Flash");
        assert_eq!(model.api, "anthropic-messages");
        assert_eq!(model.base_url, url);
        assert_eq!(model.context_window, 1_000_000);
        assert_eq!(model.max_tokens, 393_216);
        assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
        assert_eq!(
            get_supported_thinking_levels(&model),
            vec![Off, Low, Medium, High, Xhigh, Max]
        );
    }
}

#[test]
fn hy4_1_flash_routes_preserve_service_specific_limits_and_reasoning() {
    for (provider, id, api, context, output) in [
        (
            "openrouter",
            "tencent/hy4.1-flash",
            "openai-completions",
            1_048_576,
            65_536,
        ),
        (
            "huggingface",
            "tencent/Hy4.1-flash",
            "openai-completions",
            1_048_576,
            65_536,
        ),
        (
            "vercel-ai-gateway",
            "tencent/hy4.1-flash",
            "openai-responses",
            1_024_000,
            64_000,
        ),
        (
            "opencode",
            "hy4-flash-free",
            "openai-completions",
            1_048_576,
            65_536,
        ),
        (
            "opencode-go",
            "hy4-flash",
            "openai-completions",
            1_048_576,
            65_536,
        ),
    ] {
        let model = get_model(provider, id);
        assert_eq!(model.api, api);
        assert_eq!(model.context_window, context);
        assert_eq!(model.max_tokens, output);
        assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
        assert_eq!(
            get_supported_thinking_levels(&model),
            vec![ModelThinkingLevel::Off, ModelThinkingLevel::High]
        );
        assert!(model.name.contains("Hy4.1"));
    }
    assert_eq!(
        get_model("opencode", "hy4-flash-free").cost,
        cost(0.0, 0.0, 0.0, 0.0)
    );
    assert_eq!(
        get_model("vercel-ai-gateway", "tencent/hy4-flash").context_window,
        262_144
    );
    // The previous version is still served by these independent gateways.
    get_model("openrouter", "tencent/hy4-flash");
    get_model("huggingface", "tencent/Hy4-flash");
}

#[test]
fn zen_chat_routes_use_their_own_model_metadata() {
    for (id, context, output, levels) in [
        (
            "mistral-large-4",
            524_288,
            262_144,
            vec![ModelThinkingLevel::Off, ModelThinkingLevel::High],
        ),
        (
            "qwen3.8-omni-flash",
            1_000_000,
            131_072,
            vec![
                ModelThinkingLevel::Off,
                ModelThinkingLevel::Low,
                ModelThinkingLevel::Medium,
                ModelThinkingLevel::Xhigh,
            ],
        ),
    ] {
        let model = get_model("opencode", id);
        assert_eq!(model.api, "openai-completions");
        assert_eq!(model.base_url, "https://opencode.ai/inference/openai/v1");
        assert_eq!(model.context_window, context);
        assert_eq!(model.max_tokens, output);
        assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
        assert_eq!(get_supported_thinking_levels(&model), levels);
    }
    assert_eq!(
        get_model("opencode", "nemotron-3.5-super-vl-free").input,
        vec![ModelInput::Text]
    );
}

#[test]
fn retired_inkling_small_routes_do_not_remove_vercel_or_batch() {
    assert!(
        get_models("openrouter")
            .iter()
            .all(|model| model.id != "thinkingmachines/inkling-small")
    );
    get_model("openrouter", "thinkingmachines/inkling-small:batch");
    get_model("vercel-ai-gateway", "thinkingmachines/inkling-small");
    assert!(
        get_models("huggingface")
            .iter()
            .all(|model| model.id != "thinkingmachines/Inkling-Small")
    );
}

#[test]
fn bedrock_sonnet_5_5_japan_profile_uses_tokyo_runtime() {
    let model = get_model("amazon-bedrock", "jp.anthropic.claude-sonnet-5-5");
    assert_eq!(model.api, "bedrock-converse-stream");
    assert_eq!(
        model.base_url,
        "https://bedrock-runtime.ap-northeast-1.amazonaws.com"
    );
    assert_eq!(model.context_window, 1_000_000);
    assert_eq!(model.max_tokens, 128_000);
    assert_eq!(
        get_supported_thinking_levels(&model),
        vec![
            ModelThinkingLevel::Low,
            ModelThinkingLevel::Medium,
            ModelThinkingLevel::High,
            ModelThinkingLevel::Xhigh,
            ModelThinkingLevel::Max
        ]
    );
}

#[tokio::test]
async fn vercel_new_hy_flash_and_mistral_max_emit_named_effort_via_responses() {
    let models = builtin_models(Default::default());
    let provider = models
        .get_provider("vercel-ai-gateway")
        .expect("registered Vercel provider");
    for (id, level, effort) in [
        ("tencent/hy4.1-flash", None, "none"),
        ("tencent/hy4.1-flash", Some(ThinkingLevel::High), "high"),
        ("mistral/mistral-5-flash", Some(ThinkingLevel::Max), "max"),
        ("mistral/mistral-5-nano", Some(ThinkingLevel::Max), "max"),
    ] {
        let model = get_model("vercel-ai-gateway", id);
        let fetch = Arc::new(RecordingFetch::new(String::new()));
        let options = SimpleStreamOptions {
            reasoning: level,
            base: StreamOptions {
                base: ProviderRequestOptions {
                    api_key: Some("test-key".to_string()),
                    fetch: Some(fetch.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        provider
            .stream_simple(&model, &test_context(), Some(&options))
            .result()
            .await;
        let request = fetch.request();
        assert_eq!(request.url, "https://ai-gateway.vercel.sh/v1/responses");
        let HttpBody::Json(payload) = request.body else {
            panic!("expected JSON body");
        };
        assert_eq!(payload["model"], id);
        assert_eq!(payload["reasoning"]["effort"], effort);
    }
}

#[test]
fn kimi_flash_gateway_routes_use_their_published_limits_and_named_effort() {
    use ModelThinkingLevel::{High, Low, Max, Medium, Xhigh};
    for (provider, api, url, output) in [
        (
            "openrouter",
            "openai-completions",
            "https://openrouter.ai/api/v1",
            943_718,
        ),
        (
            "vercel-ai-gateway",
            "openai-responses",
            "https://ai-gateway.vercel.sh/v1",
            1_048_576,
        ),
    ] {
        let model = get_model(provider, "moonshotai/kimi-k3.2-flash");
        assert_eq!(model.api, api);
        assert_eq!(model.base_url, url);
        assert_eq!(model.context_window, 1_048_576);
        assert_eq!(model.max_tokens, output);
        assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
        assert_eq!(
            get_supported_thinking_levels(&model),
            vec![Low, Medium, High, Xhigh, Max]
        );
    }
}

#[test]
fn bedrock_fable_5_2_eu_profile_uses_frankfurt_runtime() {
    use ModelThinkingLevel::{High, Low, Max, Medium, Xhigh};
    let model = get_model("amazon-bedrock", "eu.anthropic.claude-fable-5-2");
    assert_eq!(model.api, "bedrock-converse-stream");
    assert_eq!(
        model.base_url,
        "https://bedrock-runtime.eu-central-1.amazonaws.com"
    );
    assert_eq!(model.context_window, 1_000_000);
    assert_eq!(model.max_tokens, 128_000);
    assert_eq!(
        get_supported_thinking_levels(&model),
        vec![Low, Medium, High, Xhigh, Max]
    );
    get_model("amazon-bedrock", "us.anthropic.claude-fable-5-2");
    get_model("amazon-bedrock", "global.anthropic.claude-fable-5-2");
}

#[test]
fn huggingface_removes_only_undeployed_routes_and_adds_verified_nemotron_variants() {
    use ModelThinkingLevel::{High, Low, Medium, Off};
    for id in [
        "thinkingmachines/Inkling-Small",
        "Qwen/Qwen3-30B-A3B-Instruct-2507",
        "XiaomiMiMo/MiMo-V2.6-Flash-MOPD",
    ] {
        assert!(get_models("huggingface").iter().all(|model| model.id != id));
    }
    for (id, context, output, levels) in [
        (
            "nvidia/NVIDIA-Nemotron-3-Ultra-550B-A55B-BF16",
            202_800,
            182_520,
            vec![Off, Medium, High],
        ),
        (
            "nvidia/NVIDIA-Nemotron-3-Super-120B-A12B-FP8",
            262_144,
            16_384,
            vec![Off, Low, Medium],
        ),
    ] {
        let model = get_model("huggingface", id);
        assert_eq!(model.api, "openai-completions");
        assert_eq!(model.base_url, "https://router.huggingface.co/v1");
        assert_eq!(model.context_window, context);
        assert_eq!(model.max_tokens, output);
        assert_eq!(get_supported_thinking_levels(&model), levels);
    }
    get_model("huggingface", "thinkingmachines/Inkling-2-Small");
}

#[tokio::test]
async fn vercel_kimi_flash_sends_named_reasoning_without_disabling_it() {
    let models = builtin_models(Default::default());
    let provider = models
        .get_provider("vercel-ai-gateway")
        .expect("registered Vercel provider");
    let model = get_model("vercel-ai-gateway", "moonshotai/kimi-k3.2-flash");
    for (level, effort) in [(ThinkingLevel::Low, "low"), (ThinkingLevel::Max, "max")] {
        let fetch = Arc::new(RecordingFetch::new(String::new()));
        let options = SimpleStreamOptions {
            reasoning: Some(level),
            base: StreamOptions {
                base: ProviderRequestOptions {
                    api_key: Some("test-key".to_string()),
                    fetch: Some(fetch.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        provider
            .stream_simple(&model, &test_context(), Some(&options))
            .result()
            .await;
        let request = fetch.request();
        assert_eq!(request.url, "https://ai-gateway.vercel.sh/v1/responses");
        let HttpBody::Json(payload) = request.body else {
            panic!("expected JSON body")
        };
        assert_eq!(payload["model"], model.id);
        assert_eq!(payload["reasoning"]["effort"], effort);
    }
}

#[test]
fn qwen_gateway_caps_follow_their_own_live_routes() {
    let hf = get_model("huggingface", "Qwen/Qwen3.8-27B");
    assert_eq!(hf.context_window, 262_144);
    assert_eq!(hf.max_tokens, 131_072);
    let or = get_model("openrouter", "qwen/qwen3.7-flash");
    assert_eq!(or.context_window, 1_000_000);
    assert_eq!(or.max_tokens, 131_072);
}

#[test]
fn openrouter_new_tee_routes_use_exact_tool_endpoint_limits() {
    for (id, context, output, reasoning) in [
        ("qwen/qwen3-coder-next:tee", 262_144, 65_536, false),
        ("qwen/qwen3-vl-30b-a3b-instruct:tee", 262_144, 16_384, false),
        (
            "qwen/qwen3-30b-a3b-instruct-2507:tee",
            262_144,
            65_536,
            false,
        ),
        ("mistralai/mistral-nemo:tee", 131_072, 65_536, false),
        ("tencent/hy4.1-flash:tee", 1_048_576, 65_536, true),
    ] {
        let model = get_model("openrouter", id);
        assert_eq!(model.api, "openai-completions");
        assert_eq!(model.context_window, context);
        assert_eq!(model.max_tokens, output);
        assert_eq!(model.reasoning, reasoning);
    }
    let hy4 = get_model("openrouter", "tencent/hy4.1-flash:tee");
    assert_eq!(
        get_supported_thinking_levels(&hy4),
        vec![ModelThinkingLevel::Off, ModelThinkingLevel::High]
    );
}

#[test]
fn openrouter_omits_unserved_gemini_preview_but_keeps_the_batch_model() {
    let models = get_models("openrouter");
    assert!(
        models
            .iter()
            .all(|m| m.id != "google/gemini-2.5-pro-preview")
    );
    get_model("openrouter", "google/gemini-2.5-pro:batch");
}

#[test]
fn huggingface_cohere_routes_use_their_live_router_metadata() {
    for (id, context, output) in [
        ("CohereLabs/c4ai-command-r7b-12-2024", 128_000, 4_000),
        ("CohereLabs/c4ai-command-r-plus-08-2024", 128_000, 4_000),
        ("CohereLabs/c4ai-command-a-03-2025", 256_000, 8_192),
    ] {
        let model = get_model("huggingface", id);
        assert_eq!(model.base_url, "https://router.huggingface.co/v1");
        assert_eq!(model.api, "openai-completions");
        assert_eq!(model.context_window, context);
        assert_eq!(model.max_tokens, output);
        assert!(!model.reasoning);
    }
}

#[test]
fn qwen_token_plan_1214_is_available_in_each_documented_edition() {
    for provider in [
        "qwen-token-plan",
        "qwen-token-plan-cn",
        "qwen-token-plan-individual",
    ] {
        let model = get_model(provider, "deepseek-v4.1-flash-1214");
        assert_eq!(model.api, "openai-completions");
        assert_eq!(model.base_url, get_model(provider, "qwen4-max").base_url);
        assert_eq!(model.context_window, 1_000_000);
        assert_eq!(model.max_tokens, 65_536);
        assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
        assert_eq!(model.cost, cost(0.0, 0.0, 0.0, 0.0));
        assert_eq!(
            get_supported_thinking_levels(&model),
            vec![
                ModelThinkingLevel::Off,
                ModelThinkingLevel::High,
                ModelThinkingLevel::Max
            ]
        );
        let older = get_model(provider, "deepseek-v4.1-flash-1017");
        assert_eq!(
            get_supported_thinking_levels(&older),
            vec![
                ModelThinkingLevel::Off,
                ModelThinkingLevel::High,
                ModelThinkingLevel::Max
            ]
        );
        get_model(provider, "deepseek-v4.1-flash");
        get_model(provider, "glm-5.3");
    }
}

#[test]
fn vercel_sol_reference_prices_preserve_the_long_context_boundary() {
    for (id, factor) in [
        ("openai/gpt-5.6-sol", 1.0),
        ("openai/gpt-5.6-sol-fast", 2.0),
    ] {
        let model = get_model("vercel-ai-gateway", id);
        assert_eq!(
            model.cost.rates,
            cost(5.0 * factor, 30.0 * factor, 0.5 * factor, 6.25 * factor).rates
        );
        let tiers = model.cost.tiers.as_deref().unwrap();
        assert_eq!(tiers.len(), 1);
        assert_eq!(tiers[0].input_tokens_above, 272_000);
        assert_eq!(
            tiers[0].rates,
            cost(10.0 * factor, 45.0 * factor, factor, 12.5 * factor).rates
        );
    }
}

#[test]
fn huggingface_output_limits_match_live_tool_capable_routes() {
    for (id, output) in [
        ("Qwen/Qwen3-VL-30B-A3B-Instruct", 16_384),
        ("Qwen/Qwen3-14B", 16_384),
        ("deepseek-ai/DeepSeek-V4-Flash-Vision-Exp", 262_144),
        ("google/gemma-3-27b-it", 16_384),
        ("google/gemma-3-12b-it", 16_384),
    ] {
        assert_eq!(get_model("huggingface", id).max_tokens, output, "{id}");
    }
}

#[test]
fn huggingface_restores_the_relisted_command_r_route() {
    let model = get_model("huggingface", "CohereLabs/c4ai-command-r-08-2024");
    assert_eq!(model.api, "openai-completions");
    assert_eq!(model.context_window, 128_000);
    assert_eq!(model.max_tokens, 4_000);
    assert!(!model.reasoning);
    assert_eq!(model.input, vec![ModelInput::Text]);
    assert_eq!(model.cost, cost(0.15, 0.6, 0.0, 0.0));
    get_model("huggingface", "CohereLabs/c4ai-command-r-plus-08-2024");
    get_model("huggingface", "CohereLabs/c4ai-command-r7b-12-2024");
    get_model("huggingface", "CohereLabs/c4ai-command-a-03-2025");
}

#[test]
fn openrouter_new_reasoning_tee_routes_use_their_own_output_caps() {
    use ModelThinkingLevel::{High, Low, Medium, Xhigh};
    for (id, context, input, levels) in [
        (
            "meta/muse-glimmer-1.5:tee",
            1_048_576,
            vec![ModelInput::Text, ModelInput::Image],
            vec![Low, Medium, High, Xhigh],
        ),
        (
            "openai/gpt-oss-120b:tee",
            131_072,
            vec![ModelInput::Text],
            vec![Low, Medium, High],
        ),
    ] {
        let model = get_model("openrouter", id);
        assert_eq!(model.api, "openai-completions");
        assert_eq!(model.context_window, context);
        assert_eq!(model.max_tokens, 65_536);
        assert_eq!(model.input, input);
        assert_eq!(get_supported_thinking_levels(&model), levels);
    }
}

#[test]
fn google_carbon_uses_the_default_synchronous_output_limit() {
    let model = get_model("google", "gemini-4-carbon");
    assert_eq!(model.api, "google-generative-ai");
    assert_eq!(model.context_window, 1_048_576);
    assert_eq!(model.max_tokens, 65_536);
}

#[test]
fn xiaomi_token_plans_drop_only_the_retired_text_models() {
    for provider in [
        "xiaomi-token-plan-cn",
        "xiaomi-token-plan-ams",
        "xiaomi-token-plan-sgp",
    ] {
        let models = get_models(provider);
        assert!(
            models
                .iter()
                .all(|m| !matches!(m.id.as_str(), "mimo-v2.5" | "mimo-v2.5-pro"))
        );
        for id in [
            "mimo-v2.6-flash",
            "mimo-v2.6-pro",
            "mimo-v2.6-pro-ultraspeed",
        ] {
            get_model(provider, id);
        }
    }
}

#[tokio::test]
async fn ant_ling_new_multimodal_models_use_the_documented_thinking_toggle() {
    for (id, output) in [("Ling-3.3-flash", 32_768), ("Ling-3.2-air", 256_000)] {
        let model = get_model("ant-ling", id);
        assert_eq!(model.api, "openai-completions");
        assert_eq!(model.base_url, "https://api.ant-ling.com/v1");
        assert_eq!(model.context_window, 1_000_000);
        assert_eq!(model.max_tokens, output);
        assert_eq!(model.input, vec![ModelInput::Text, ModelInput::Image]);
        assert_eq!(
            get_supported_thinking_levels(&model),
            vec![ModelThinkingLevel::Off, ModelThinkingLevel::High]
        );
        for (reasoning, expected) in [(None, "disabled"), (Some(ThinkingLevel::High), "enabled")] {
            let payload = capture_simple_payload(
                &model,
                SimpleStreamOptions {
                    base: StreamOptions {
                        base: ProviderRequestOptions {
                            api_key: Some("test-ant-ling-key".to_string()),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    reasoning,
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(payload["thinking"], json!({ "type": expected }));
            assert!(payload.get("reasoning_effort").is_none());
            assert!(payload.get("reasoning").is_none());
        }
    }
}

#[test]
fn openrouter_omits_confirmed_unserved_routes() {
    let models = get_models("openrouter");
    for id in [
        "anthracite-org/magnum-v4-72b",
        "anthropic/claude-3-haiku",
        "anthropic/claude-opus-4",
        "anthropic/claude-opus-4.1:batch",
        "anthropic/claude-sonnet-4",
        "arcee-ai/trinity-large-thinking",
        "bytedance-seed/seed-1.6",
        "bytedance-seed/seed-1.6-flash",
        "bytedance-seed/seed-2.0-code",
        "cohere/north-mini-code:free",
        "dots-studio/dots-3-note-preview:free",
        "google/gemini-3.1-flash-lite-preview",
        "inception/mercury-2",
        "inclusionai/ling-3.0-flash",
        "inclusionai/ling-3.0-flash-fin",
        "inclusionai/ling-3.0-flash-fin:free",
        "inclusionai/ling-3.0-flash-sante:free",
        "inclusionai/ling-3.0-tiny",
        "kwaipilot/kat-coder-pro-v2",
        "kwaipilot/kat-coder-pro-v2.5",
        "liquid/lfm-2.5-2.6b:free",
        "mancer/weaver",
        "meituan/longcat-2.0",
        "minimax/minimax-m1",
        "minimax/minimax-m2",
        "minimax/minimax-m2.1",
        "mistralai/devstral-2512",
        "mistralai/mistral-medium-3",
        "mistralai/mistral-medium-3.1",
        "mistralai/mistral-saba",
        "mistralai/mixtral-8x22b-instruct",
        "moondream/moondream3-preview",
        "moondream/moondream3.1-9b-a2b",
        "moonshotai/kimi-k2",
        "moonshotai/kimi-k2-0905",
        "moonshotai/kimi-k2-thinking",
        "nousresearch/hermes-4-405b",
        "nvidia/nemotron-3-nano-30b-a3b",
        "nvidia/nemotron-3.5-content-safety",
        "openai/gpt-3.5-turbo",
        "openai/gpt-3.5-turbo-0613",
        "openai/gpt-3.5-turbo-16k",
        "openai/gpt-4-turbo",
        "openai/o1",
        "openai/o3-mini",
        "openai/o3-mini-high",
        "openai/o4-mini",
        "openai/o4-mini-high",
        "poolside/laguna-s-2.1",
        "poolside/laguna-s-2.1:free",
        "poolside/laguna-xs-2.1",
        "poolside/laguna-xs-2.1:free",
        "qwen/qwen-2.5-7b-instruct",
        "qwen/qwen-plus-2025-07-28",
        "qwen/qwen3-235b-a22b",
        "qwen/qwen3-235b-a22b-thinking-2507",
        "qwen/qwen3-30b-a3b-thinking-2507",
        "qwen/qwen3-8b",
        "qwen/qwen3-coder-plus",
        "qwen/qwen3-max",
        "qwen/qwen3-max-thinking",
        "qwen/qwen3-next-80b-a3b-thinking",
        "qwen/qwen3-vl-235b-a22b-thinking",
        "qwen/qwen3-vl-30b-a3b-thinking",
        "qwen/qwen3-vl-32b-instruct",
        "qwen/qwen3-vl-8b-thinking",
        "qwen/qwen3.6-max-preview",
        "recursive/flint-v1.0:free",
        "sao10k/l3.1-euryale-70b",
        "stepfun/step-5-preview",
        "undi95/remm-slerp-l2-13b",
        "x-ai/grok-build-0.1",
        "xiaomi/mimo-v2.5",
        "xiaomi/mimo-v2.5-pro",
        "z-ai/glm-5-turbo",
    ] {
        assert!(models.iter().all(|model| model.id != id), "{id}");
    }
    for id in [
        "anthropic/claude-opus-4.1",
        "anthropic/claude-sonnet-4.6",
        "google/gemini-3.1-flash-lite",
        "google/gemini-2.5-pro:batch",
        "inclusionai/ling-3.2-flash",
        "z-ai/glm-4.7",
    ] {
        assert!(models.iter().any(|model| model.id == id), "{id}");
    }
}

#[test]
fn openrouter_latest_aliases_use_their_advertised_targets_and_limits() {
    use ModelThinkingLevel::{High, Low, Max, Medium, Minimal, Off, Xhigh};
    for (id, context, output, input, levels) in [
        (
            "~google/gemini-helium-latest",
            1_048_576,
            65_536,
            vec![ModelInput::Text, ModelInput::Image],
            vec![Minimal, Low, Medium, High, Xhigh],
        ),
        (
            "~google/gemini-flash-latest",
            1_048_576,
            65_536,
            vec![ModelInput::Text, ModelInput::Image],
            vec![Minimal, Low, Medium, High, Xhigh],
        ),
        (
            "~moonshotai/kimi-pro-latest:tee",
            1_048_576,
            65_535,
            vec![ModelInput::Text, ModelInput::Image],
            vec![Off, Low, High, Max],
        ),
        (
            "~z-ai/glm-latest:tee",
            262_144,
            131_072,
            vec![ModelInput::Text, ModelInput::Image],
            vec![Low, High, Max],
        ),
        (
            "~z-ai/glm-latest:free",
            1_048_576,
            943_718,
            vec![ModelInput::Text],
            vec![Low, High, Max],
        ),
    ] {
        let model = get_model("openrouter", id);
        assert_eq!(model.api, "openai-completions", "{id}");
        assert_eq!(model.base_url, "https://openrouter.ai/api/v1", "{id}");
        assert_eq!(model.context_window, context, "{id}");
        assert_eq!(model.max_tokens, output, "{id}");
        assert_eq!(model.input, input, "{id}");
        assert_eq!(get_supported_thinking_levels(&model), levels, "{id}");
    }
    assert_eq!(
        get_model("openrouter", "~z-ai/glm-latest:free").cost,
        cost(0.0, 0.0, 0.0, 0.0)
    );
    assert_eq!(
        get_model("openrouter", "~moonshotai/kimi-pro-latest:tee").cost,
        cost(2.7, 13.5, 0.27, 0.0)
    );
    assert_eq!(
        get_model("openrouter", "~z-ai/glm-latest:tee").cost,
        cost(1.4, 4.4, 0.25998, 0.0)
    );
}

#[test]
fn vercel_new_1214_ultrafast_and_helium_keep_conservative_output_limits() {
    use ModelThinkingLevel::{High, Low, Max, Medium, Minimal, Off, Xhigh};
    for (id, output, levels, reference_price) in [
        (
            "deepseek/deepseek-v4.1-flash-1214-ultrafast",
            384_000,
            vec![Off, Low, Medium, High, Max],
            cost(0.375, 1.5, 0.0075, 0.0),
        ),
        (
            "google/gemini-helium",
            65_536,
            vec![Minimal, Low, Medium, High, Xhigh],
            cost(1.5, 7.5, 0.075, 0.0),
        ),
    ] {
        let model = get_model("vercel-ai-gateway", id);
        assert_eq!(model.api, "anthropic-messages", "{id}");
        assert_eq!(model.base_url, "https://ai-gateway.vercel.sh", "{id}");
        assert_eq!(model.context_window, 1_048_576, "{id}");
        assert_eq!(model.max_tokens, output, "{id}");
        assert_eq!(
            model.input,
            vec![ModelInput::Text, ModelInput::Image],
            "{id}"
        );
        assert_eq!(get_supported_thinking_levels(&model), levels, "{id}");
        assert_eq!(model.cost, reference_price, "{id}");
    }
}

#[test]
fn openrouter_drops_unlisted_muse_spark_contributor_routes_only() {
    let models = get_models("openrouter");
    for id in [
        "meta/muse-spark-1.2-contributor",
        "meta/muse-spark-1.3-contributor",
    ] {
        assert!(models.iter().all(|model| model.id != id), "{id}");
    }
    get_model("openrouter", "meta/muse-spark-1.2");
    get_model("openrouter", "meta/muse-spark-1.3");
}
