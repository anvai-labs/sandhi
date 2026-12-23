//! Stable wire facts and curated model descriptors for known providers.
//!
//! Per TD-0004, Sandhi owns catalog **data** — curated, release-versioned model
//! descriptors (id, context window, max output, wire capabilities; **no pricing** —
//! the measure-vs-price line is held). Consumers such as Victor own catalog
//! **policy** (which models to expose/select, discovery UX) on top of this data.
//! Sandhi additionally owns transport facts (canonical slug, aliases, endpoint
//! routing). Admitting a provider's model data here does not advertise pricing or
//! dictate selection policy.

use sandhi_core::{
    EndpointFamilyV1, ModelDescriptorV1, ProviderCapabilitiesV1, ProviderDescriptorV1,
    ThinkingCapabilityV1, ThinkingEncodingV1,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelEndpointRoute {
    pub model_prefix: &'static str,
    pub base_url: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenAiCompatProviderSpec {
    pub slug: &'static str,
    pub aliases: &'static [&'static str],
    pub base_url: &'static str,
    pub model_routes: &'static [ModelEndpointRoute],
    /// Host option name → provider HTTP header. Sandhi owns the wire spelling; hosts provide
    /// only values through the typed runtime's explicit header map.
    pub header_options: &'static [(&'static str, &'static str)],
    /// Named endpoint option → base URL for providers with region/plan-specific routing.
    pub endpoint_options: &'static [(&'static str, &'static str)],
    /// The response header carrying this vendor's request id, when it deviates from the
    /// de-facto standard (`x-request-id` / `request-id`). A transport fact like
    /// `base_url` — vendor differences are DATA on the spec, not code branches
    /// (e.g. Moonshot's `Msh-Request-Id`).
    pub request_id_header: Option<&'static str>,
    /// The request header carrying this vendor's per-conversation affinity key, when it has
    /// one. Sandhi maps the neutral `ProviderRequest::session_id` onto it — and onto nothing
    /// else: attribution (`subject_id`/`group_id`/`virtual_key_id`) is metering input and
    /// stays out-of-band by construction (ADR-0001 §4). A transport fact like
    /// [`Self::request_id_header`] — vendor differences are DATA on the spec, not code branches
    /// (e.g. InferFlux's `x-inferflux-session-id`, ADR-0008).
    pub session_header: Option<&'static str>,
    /// The request header carrying this vendor's per-request correlation id, when it has one.
    /// Unlike `session_header` (adapter-injected — the key lives in neutral metadata), the
    /// correlation id is MINTED by the caller (the proxy mints it at admission, TD-0021/G20
    /// seam), so injection is caller-owned via per-call wire headers (TD-0022 D1); this fact
    /// supplies only the vendor's header NAME. The value sandhi sends is the same id that
    /// becomes the usage event's `request_id` — upstream logs and sandhi events correlate 1:1
    /// (e.g. InferFlux's `x-inferflux-client-request-id`, ADR-0008).
    pub client_request_id_header: Option<&'static str>,
}

impl OpenAiCompatProviderSpec {
    #[must_use]
    pub fn base_url_for_model(&self, model: &str) -> &'static str {
        self.model_routes
            .iter()
            .find(|route| model.starts_with(route.model_prefix))
            .map_or(self.base_url, |route| route.base_url)
    }
}

const MOONSHOT_ROUTES: &[ModelEndpointRoute] = &[ModelEndpointRoute {
    model_prefix: "kimi-k3",
    base_url: "https://api.moonshot.ai/v1",
}];

pub const OPENAI_COMPAT_PROVIDER_SPECS: &[OpenAiCompatProviderSpec] = &[
    OpenAiCompatProviderSpec {
        slug: "openai",
        aliases: &[],
        base_url: "https://api.openai.com/v1",
        model_routes: &[],
        header_options: &[],
        endpoint_options: &[],
        request_id_header: None,
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "moonshot",
        aliases: &["kimi"],
        base_url: "https://api.moonshot.cn/v1",
        model_routes: MOONSHOT_ROUTES,
        header_options: &[],
        endpoint_options: &[],
        request_id_header: Some("msh-request-id"),
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "together",
        aliases: &[],
        base_url: "https://api.together.xyz/v1",
        model_routes: &[],
        header_options: &[],
        endpoint_options: &[],
        request_id_header: None,
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "groq",
        aliases: &["groqcloud"],
        base_url: "https://api.groq.com/openai/v1",
        model_routes: &[],
        header_options: &[],
        endpoint_options: &[],
        request_id_header: None,
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "cerebras",
        aliases: &[],
        base_url: "https://api.cerebras.ai/v1",
        model_routes: &[],
        header_options: &[],
        endpoint_options: &[],
        request_id_header: None,
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "fireworks",
        aliases: &[],
        base_url: "https://api.fireworks.ai/inference/v1",
        model_routes: &[],
        header_options: &[],
        endpoint_options: &[],
        request_id_header: None,
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "openrouter",
        aliases: &[],
        base_url: "https://openrouter.ai/api/v1",
        model_routes: &[],
        header_options: &[("site_url", "HTTP-Referer"), ("site_name", "X-Title")],
        endpoint_options: &[],
        request_id_header: None,
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "xai",
        aliases: &["grok"],
        base_url: "https://api.x.ai/v1",
        model_routes: &[],
        header_options: &[],
        endpoint_options: &[],
        request_id_header: None,
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "mistral",
        aliases: &[],
        base_url: "https://api.mistral.ai/v1",
        model_routes: &[],
        header_options: &[],
        endpoint_options: &[],
        request_id_header: None,
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "deepseek",
        aliases: &[],
        base_url: "https://api.deepseek.com/v1",
        model_routes: &[],
        header_options: &[],
        endpoint_options: &[],
        request_id_header: None,
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "zai",
        aliases: &[
            "zhipu",
            "zhipuai",
            "zai-coding-plan",
            "zai-coding",
            "glm-coding",
        ],
        base_url: "https://api.z.ai/api/paas/v4",
        model_routes: &[],
        header_options: &[],
        endpoint_options: &[
            ("standard", "https://api.z.ai/api/paas/v4"),
            ("coding", "https://api.z.ai/api/coding/paas/v4"),
            ("china", "https://open.bigmodel.cn/api/paas/v4"),
            (
                "china-coding",
                "https://open.bigmodel.cn/api/coding/paas/v4",
            ),
        ],
        request_id_header: None,
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "qwen",
        aliases: &["dashscope", "alibaba"],
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        model_routes: &[],
        header_options: &[],
        endpoint_options: &[
            (
                "standard",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
            ),
            ("portal", "https://portal.qwen.ai/v1"),
            ("coding", "https://coding.dashscope.aliyuncs.com/v1"),
        ],
        request_id_header: None,
        session_header: None,
        client_request_id_header: None,
    },
    OpenAiCompatProviderSpec {
        slug: "inferflux",
        aliases: &[],
        // Self-hosted InferFlux (inferfluxd, v0.1.0) binds 0.0.0.0:8080 by default and speaks
        // the OpenAI Chat Completions dialect at /v1. With no API keys configured server-side
        // it serves anonymous read+generate, so a placeholder bearer is accepted, never
        // rejected; a secured deployment resolves its real key from the vault as usual.
        base_url: "http://127.0.0.1:8080/v1",
        model_routes: &[],
        header_options: &[],
        endpoint_options: &[],
        // InferFlux emits no request-id response header (only a child `traceparent`).
        request_id_header: None,
        // InferFlux's optional stateful KV/prefix-cache lease layer reads this header on
        // generation requests (`runtime.scheduler.session_handles.enabled`, default false,
        // TTL 300s, max 1024 sessions). Sandhi sends it whenever a session id is present;
        // a server with the feature off ignores it (ADR-0008 D5).
        session_header: Some("x-inferflux-session-id"),
        // InferFlux logs/metrics key on this per-request id (body field or header).
        client_request_id_header: Some("x-inferflux-client-request-id"),
    },
];

#[must_use]
pub fn resolve_openai_compat_provider(name: &str) -> Option<&'static OpenAiCompatProviderSpec> {
    let normalized = name.trim().to_ascii_lowercase();
    OPENAI_COMPAT_PROVIDER_SPECS.iter().find(|spec| {
        spec.slug == normalized || spec.aliases.iter().any(|alias| *alias == normalized)
    })
}

#[must_use]
pub fn openai_compat_descriptor(name: &str) -> Option<ProviderDescriptorV1> {
    let spec = resolve_openai_compat_provider(name)?;
    let models = compat_models(spec.slug);
    Some(ProviderDescriptorV1 {
        schema_version: sandhi_core::CHAT_SCHEMA_VERSION_V1.into(),
        slug: spec.slug.into(),
        aliases: spec.aliases.iter().map(|alias| (*alias).into()).collect(),
        endpoint_family: EndpointFamilyV1::OpenaiChatCompletions,
        base_url: spec.base_url.into(),
        capabilities: ProviderCapabilitiesV1 {
            streaming: true,
            tools: true,
            parallel_tool_calls: true,
            prompt_cache_usage: true,
            ..ProviderCapabilitiesV1::default()
        },
        // Models remain empty until a stable model descriptor is explicitly admitted. Sandhi
        // must not manufacture volatile capabilities merely because a provider shares a wire.
        models,
        extensions: BTreeMap::from([
            (
                "header_options".into(),
                serde_json::Value::Object(
                    spec.header_options
                        .iter()
                        .map(|(option, header)| {
                            (
                                (*option).into(),
                                serde_json::Value::String((*header).into()),
                            )
                        })
                        .collect(),
                ),
            ),
            (
                "endpoint_options".into(),
                serde_json::Value::Object(
                    spec.endpoint_options
                        .iter()
                        .map(|(option, base_url)| {
                            (
                                (*option).into(),
                                serde_json::Value::String((*base_url).into()),
                            )
                        })
                        .collect(),
                ),
            ),
        ]),
    })
}

/// Curated Anthropic (Claude) model descriptors — catalog **data** (TD-0004).
///
/// Sourced from Anthropic's Models overview (platform.claude.com), current as of 2026-07.
/// Context windows and max output are stable facts; **no pricing** is carried (the
/// measure-vs-price line is held). Selection/exposure policy is the consumer's job.
#[must_use]
pub fn anthropic_models() -> Vec<ModelDescriptorV1> {
    let caps = ProviderCapabilitiesV1 {
        streaming: true,
        tools: true,
        parallel_tool_calls: true,
        vision: true,
        reasoning: true,
        prompt_cache_usage: true,
        ..ProviderCapabilitiesV1::default()
    };
    [
        ("claude-fable-5", "Claude Fable 5", 1_000_000u64, 131_072u64),
        ("claude-opus-4-8", "Claude Opus 4.8", 1_000_000, 131_072),
        ("claude-sonnet-5", "Claude Sonnet 5", 1_000_000, 131_072),
        ("claude-sonnet-4-6", "Claude Sonnet 4.6", 1_000_000, 65_536),
        (
            "claude-haiku-4-5-20251001",
            "Claude Haiku 4.5",
            200_000,
            65_536,
        ),
    ]
    .into_iter()
    .map(
        |(id, display_name, max_input, max_output)| ModelDescriptorV1 {
            id: id.into(),
            aliases: if id == "claude-haiku-4-5-20251001" {
                vec!["claude-haiku-4-5".into()]
            } else {
                Vec::new()
            },
            max_input_tokens: Some(max_input),
            max_output_tokens: Some(max_output),
            default_temperature: Some(1.0),
            capabilities: caps.clone(),
            thinking: if id == "claude-sonnet-4-6" {
                let mut capability = ThinkingCapabilityV1::effort(
                    ThinkingEncodingV1::AnthropicMessages,
                    &["low", "medium", "high", "max"],
                    Some("high"),
                );
                capability.can_disable = true;
                capability
            } else {
                ThinkingCapabilityV1::unsupported()
            },
            endpoint_url: None,
            extensions: BTreeMap::from([("display_name".into(), serde_json::json!(display_name))]),
        },
    )
    .collect()
}

/// Curated Gemini model descriptors — catalog DATA (TD-0004). Sourced from Google's Gemini API
/// Models reference (ai.google.dev), current as of 2026-07. No pricing.
#[must_use]
pub fn gemini_models() -> Vec<ModelDescriptorV1> {
    let caps = ProviderCapabilitiesV1 {
        streaming: true,
        tools: true,
        parallel_tool_calls: true,
        vision: true,
        audio_input: true,
        file_input: true,
        structured_output: true,
        reasoning: true,
        prompt_cache_usage: true,
    };
    [
        ("gemini-3-pro", "Gemini 3 Pro", 1_048_576u64, 65_536u64),
        ("gemini-3-flash", "Gemini 3 Flash", 1_048_576, 65_536),
        (
            "gemini-3-flash-preview",
            "Gemini 3 Flash Preview",
            1_048_576,
            65_536,
        ),
    ]
    .into_iter()
    .map(
        |(id, display_name, max_input, max_output)| ModelDescriptorV1 {
            id: id.into(),
            aliases: Vec::new(),
            max_input_tokens: Some(max_input),
            max_output_tokens: Some(max_output),
            default_temperature: Some(1.0),
            capabilities: caps.clone(),
            thinking: if id == "gemini-3-flash-preview" {
                ThinkingCapabilityV1::effort(
                    ThinkingEncodingV1::GeminiGenerateContent,
                    &["minimal", "low", "medium", "high"],
                    Some("high"),
                )
            } else {
                ThinkingCapabilityV1::unsupported()
            },
            endpoint_url: None,
            extensions: BTreeMap::from([("display_name".into(), serde_json::json!(display_name))]),
        },
    )
    .collect()
}

/// Curated OpenAI model descriptors — catalog DATA (TD-0004). Sourced from OpenAI's API Models
/// reference (developers.openai.com), current as of 2026-07. No pricing.
#[must_use]
pub fn openai_models() -> Vec<ModelDescriptorV1> {
    let caps = ProviderCapabilitiesV1 {
        streaming: true,
        tools: true,
        parallel_tool_calls: true,
        vision: true,
        reasoning: true,
        prompt_cache_usage: true,
        structured_output: true,
        ..ProviderCapabilitiesV1::default()
    };
    let effort = ThinkingCapabilityV1::effort(
        ThinkingEncodingV1::OpenaiChat,
        &["low", "medium", "high"],
        None,
    );
    [
        ("gpt-5", "GPT-5", 400_000u64, 128_000u64),
        ("gpt-5-chat-latest", "GPT-5 Chat", 128_000, 16_384),
    ]
    .into_iter()
    .map(
        |(id, display_name, max_input, max_output)| ModelDescriptorV1 {
            id: id.into(),
            aliases: Vec::new(),
            max_input_tokens: Some(max_input),
            max_output_tokens: Some(max_output),
            default_temperature: Some(1.0),
            capabilities: caps.clone(),
            thinking: effort.clone(),
            endpoint_url: None,
            extensions: BTreeMap::from([("display_name".into(), serde_json::json!(display_name))]),
        },
    )
    .collect()
}

/// Curated model descriptors for a native (non-OpenAI-compat) provider slug.
/// Admit new providers here; an unknown slug yields an empty list (no invented facts).
#[must_use]
pub fn native_models(slug: &str) -> Vec<ModelDescriptorV1> {
    match slug {
        "anthropic" => anthropic_models(),
        "gemini" => gemini_models(),
        "ollama" => [
            ("qwen3:8b", false),
            ("qwen3.5:2b", true),
            ("qwen3.5:27b-q4_K_M", true),
        ]
        .into_iter()
        .map(|(id, vision)| ModelDescriptorV1 {
            id: id.into(),
            aliases: Vec::new(),
            max_input_tokens: None,
            max_output_tokens: None,
            default_temperature: None,
            capabilities: ProviderCapabilitiesV1 {
                streaming: true,
                tools: true,
                vision,
                reasoning: true,
                ..ProviderCapabilitiesV1::default()
            },
            thinking: ThinkingCapabilityV1 {
                supported: true,
                encoding: Some(ThinkingEncodingV1::OllamaChat),
                can_disable: true,
                ..ThinkingCapabilityV1::unsupported()
            },
            endpoint_url: None,
            extensions: BTreeMap::new(),
        })
        .collect(),
        _ => Vec::new(),
    }
}

/// Shared builder for a curated OpenAI-compat model entry. `max_output_tokens` is
/// `None` where the vendor does not document a stable cap — no invented facts.
fn compat_entry(
    id: &str,
    display_name: &str,
    max_input: u64,
    max_output: Option<u64>,
    capabilities: ProviderCapabilitiesV1,
) -> ModelDescriptorV1 {
    ModelDescriptorV1 {
        id: id.into(),
        aliases: Vec::new(),
        max_input_tokens: Some(max_input),
        max_output_tokens: max_output,
        default_temperature: Some(1.0),
        capabilities,
        thinking: ThinkingCapabilityV1::unsupported(),
        endpoint_url: None,
        extensions: BTreeMap::from([("display_name".into(), serde_json::json!(display_name))]),
    }
}

/// A Z.AI reasoning-only model: 1M context, 128K output, multimodal input,
/// `reasoning_effort` low/high/max (default `max`), thinking cannot be disabled.
fn zai_reasoning_entry(id: &str, display_name: &str) -> ModelDescriptorV1 {
    let mut model = compat_entry(
        id,
        display_name,
        1_000_000,
        Some(131_072),
        ProviderCapabilitiesV1 {
            vision: true,
            reasoning: true,
            structured_output: true,
            prompt_cache_usage: true,
            ..compat_base_caps()
        },
    );
    model.default_temperature = None;
    model.thinking = ThinkingCapabilityV1::effort(
        ThinkingEncodingV1::ZaiOpenaiChat,
        &["low", "high", "max"],
        Some("max"),
    );
    model
}

/// Baseline capabilities every seeded compat lineup shares (chat + streaming + tools).
fn compat_base_caps() -> ProviderCapabilitiesV1 {
    ProviderCapabilitiesV1 {
        streaming: true,
        tools: true,
        parallel_tool_calls: true,
        ..ProviderCapabilitiesV1::default()
    }
}

/// Curated model descriptors for an OpenAI-compatible provider slug (TD-0004).
///
/// Seeding policy: **first-party model vendors** (openai, moonshot, xai, deepseek,
/// mistral, zai, qwen) plus the stable flagship rows of hosting providers
/// (groq, cerebras) carry curated lineups; **aggregators** (together, fireworks,
/// openrouter) deliberately stay empty — their hosting catalogs are dynamic, so
/// consumers use live `GET /models` discovery there. Facts current as of 2026-07;
/// no pricing (measure-vs-price line held). An unknown slug yields an empty list.
fn compat_models(slug: &str) -> Vec<ModelDescriptorV1> {
    let base = compat_base_caps();
    let reasoning = ProviderCapabilitiesV1 {
        reasoning: true,
        ..compat_base_caps()
    };
    match slug {
        "moonshot" => vec![ModelDescriptorV1 {
            id: "kimi-k3".into(),
            aliases: Vec::new(),
            max_input_tokens: Some(1_048_576),
            max_output_tokens: None,
            default_temperature: Some(1.0),
            capabilities: ProviderCapabilitiesV1 {
                streaming: true,
                tools: true,
                parallel_tool_calls: true,
                vision: true,
                reasoning: true,
                ..ProviderCapabilitiesV1::default()
            },
            thinking: ThinkingCapabilityV1::effort(
                ThinkingEncodingV1::OpenaiChat,
                &["low", "high", "max"],
                None,
            ),
            endpoint_url: Some("https://api.moonshot.ai/v1".into()),
            extensions: BTreeMap::new(),
        }],
        "openai" => openai_models(),
        "xai" => vec![
            compat_entry(
                "grok-4-1-fast",
                "Grok 4.1 Fast",
                2_000_000,
                None,
                ProviderCapabilitiesV1 {
                    vision: true,
                    ..reasoning.clone()
                },
            ),
            compat_entry(
                "grok-4",
                "Grok 4",
                256_000,
                None,
                ProviderCapabilitiesV1 {
                    vision: true,
                    ..reasoning.clone()
                },
            ),
        ],
        "deepseek" => {
            let mut models = vec![
                compat_entry(
                    "deepseek-chat",
                    "DeepSeek Chat",
                    131_072,
                    Some(8_192),
                    ProviderCapabilitiesV1 {
                        prompt_cache_usage: true,
                        ..base.clone()
                    },
                ),
                compat_entry(
                    "deepseek-reasoner",
                    "DeepSeek Reasoner",
                    131_072,
                    Some(65_536),
                    ProviderCapabilitiesV1 {
                        // Historical compatibility snapshot; not current-model qualification.
                        tools: false,
                        parallel_tool_calls: false,
                        prompt_cache_usage: true,
                        ..reasoning.clone()
                    },
                ),
            ];
            // Current canonical IDs verified against the vendor's /models schema
            // on 2026-11-13. Keep legacy entries/order unchanged; no alias guessing.
            // Sources and unqualified capability flags: TD-0004, DeepSeek refresh.
            for (id, name, vision) in [
                ("deepseek-flash", "DeepSeek-V4.1-Flash", true),
                ("deepseek-v4-pro", "DeepSeek-V4-Pro", false),
            ] {
                let mut model = compat_entry(
                    id,
                    name,
                    1_048_576,
                    Some(393_216),
                    ProviderCapabilitiesV1 {
                        streaming: true,
                        tools: true,
                        vision,
                        reasoning: true,
                        prompt_cache_usage: true,
                        ..ProviderCapabilitiesV1::default()
                    },
                );
                // Thinking is on by default and ignores temperature. Do not
                // advertise the generic compat helper's temperature as a fact.
                model.default_temperature = None;
                model.thinking = ThinkingCapabilityV1::effort(
                    ThinkingEncodingV1::OpenaiChat,
                    &["low", "high", "max"],
                    None,
                );
                models.push(model);
            }
            models
        }
        "mistral" => vec![
            compat_entry(
                "mistral-large-latest",
                "Mistral Large",
                131_072,
                None,
                ProviderCapabilitiesV1 {
                    structured_output: true,
                    ..base.clone()
                },
            ),
            compat_entry("codestral-latest", "Codestral", 262_144, None, base.clone()),
        ],
        "zai" => vec![
            {
                let mut model = compat_entry(
                    "glm-5.3",
                    "GLM-5.3",
                    1_000_000,
                    Some(131_072),
                    ProviderCapabilitiesV1 {
                        structured_output: true,
                        prompt_cache_usage: true,
                        ..reasoning.clone()
                    },
                );
                model.default_temperature = None;
                model.thinking = ThinkingCapabilityV1::effort(
                    ThinkingEncodingV1::ZaiOpenaiChat,
                    &["low", "high", "max"],
                    Some("max"),
                );
                model
            },
            // GLM-5.3-Flash and GLM-5.4 (docs.z.ai model pages): a 1M context
            // window with a 128K output limit, image/video/file input, and
            // `reasoning_effort` low/high/max with `max` recommended. The pages
            // state "thinking.type only supports enabled", so these models stay
            // reasoning-only: `can_disable` is false and an admitted disable is
            // refused rather than silently ignored upstream. Thinking is on by
            // default, so no default temperature is advertised.
            zai_reasoning_entry("glm-5.3-flash", "GLM-5.3 Flash"),
            zai_reasoning_entry("glm-5.4", "GLM-5.4"),
            compat_entry(
                "glm-4.6",
                "GLM-4.6",
                204_800,
                Some(131_072),
                reasoning.clone(),
            ),
            compat_entry("glm-4.5-air", "GLM-4.5 Air", 131_072, None, reasoning),
        ],
        "qwen" => vec![
            {
                let mut model = compat_entry(
                    "qwen3.7-plus",
                    "Qwen3.7 Plus",
                    983_616,
                    Some(131_072),
                    ProviderCapabilitiesV1 {
                        vision: true,
                        structured_output: true,
                        reasoning: true,
                        prompt_cache_usage: true,
                        ..base.clone()
                    },
                );
                model.default_temperature = None;
                let mut thinking =
                    ThinkingCapabilityV1::budget(ThinkingEncodingV1::QwenOpenaiChat, 1, 262_144);
                thinking.can_disable = true;
                model.thinking = thinking;
                model
            },
            compat_entry(
                "qwen3-max",
                "Qwen3 Max",
                262_144,
                Some(65_536),
                base.clone(),
            ),
            compat_entry(
                "qwen3-coder-plus",
                "Qwen3 Coder Plus",
                1_048_576,
                Some(65_536),
                base.clone(),
            ),
        ],
        "groq" => vec![compat_entry(
            "llama-3.3-70b-versatile",
            "Llama 3.3 70B Versatile",
            131_072,
            Some(32_768),
            base.clone(),
        )],
        "cerebras" => vec![compat_entry(
            "llama-3.3-70b",
            "Llama 3.3 70B",
            131_072,
            None,
            base,
        )],
        _ => Vec::new(),
    }
}

/// Resolve every provider family supported by the typed runtime. This is the single catalog
/// surface used by bindings and gateway discovery; consumers must not duplicate endpoint facts.
#[must_use]
pub fn provider_descriptor(name: &str) -> Option<ProviderDescriptorV1> {
    if let Some(descriptor) = openai_compat_descriptor(name) {
        return Some(descriptor);
    }

    let normalized = name.trim().to_ascii_lowercase();
    let (slug, aliases, endpoint_family, base_url, capabilities) = match normalized.as_str() {
        "anthropic" | "claude" => (
            "anthropic",
            &["claude"][..],
            EndpointFamilyV1::AnthropicMessages,
            "https://api.anthropic.com",
            ProviderCapabilitiesV1 {
                streaming: true,
                tools: true,
                parallel_tool_calls: true,
                vision: true,
                prompt_cache_usage: true,
                reasoning: true,
                ..ProviderCapabilitiesV1::default()
            },
        ),
        "gemini" | "google" => (
            "gemini",
            &["google"][..],
            EndpointFamilyV1::GeminiGenerateContent,
            "https://generativelanguage.googleapis.com/v1beta",
            ProviderCapabilitiesV1 {
                streaming: true,
                tools: true,
                parallel_tool_calls: true,
                vision: true,
                audio_input: true,
                file_input: true,
                structured_output: true,
                reasoning: true,
                prompt_cache_usage: true,
            },
        ),
        "cohere" => (
            "cohere",
            &[][..],
            EndpointFamilyV1::CohereChat,
            "https://api.cohere.com",
            ProviderCapabilitiesV1 {
                streaming: true,
                tools: true,
                parallel_tool_calls: true,
                vision: true,
                prompt_cache_usage: true,
                ..ProviderCapabilitiesV1::default()
            },
        ),
        "ollama" => (
            "ollama",
            &[][..],
            EndpointFamilyV1::OllamaChat,
            "http://localhost:11434",
            ProviderCapabilitiesV1 {
                streaming: true,
                tools: true,
                parallel_tool_calls: true,
                vision: true,
                structured_output: true,
                ..ProviderCapabilitiesV1::default()
            },
        ),
        _ => return None,
    };

    Some(ProviderDescriptorV1 {
        schema_version: sandhi_core::CHAT_SCHEMA_VERSION_V1.into(),
        slug: slug.into(),
        aliases: aliases.iter().map(|alias| (*alias).into()).collect(),
        endpoint_family,
        base_url: base_url.into(),
        capabilities,
        models: native_models(slug),
        extensions: BTreeMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sandhi_core::chat::ThinkingRequestV1;

    #[test]
    fn resolves_aliases_to_canonical_slugs() {
        assert_eq!(
            resolve_openai_compat_provider("kimi").map(|spec| spec.slug),
            Some("moonshot")
        );
        assert_eq!(
            resolve_openai_compat_provider("groq").map(|spec| spec.slug),
            Some("groq")
        );
    }

    #[test]
    fn moonshot_routes_models_without_duplicating_adapters() {
        let spec = resolve_openai_compat_provider("moonshot").unwrap();
        assert_eq!(
            spec.base_url_for_model("kimi-k3"),
            "https://api.moonshot.ai/v1"
        );
        assert_eq!(
            spec.base_url_for_model("kimi-k2-thinking"),
            "https://api.moonshot.cn/v1"
        );
        let descriptor = openai_compat_descriptor("kimi").unwrap();
        assert_eq!(descriptor.models[0].default_temperature, Some(1.0));
        assert_eq!(
            descriptor.models[0]
                .thinking
                .effort
                .as_ref()
                .expect("effort capability")
                .values
                .clone(),
            ["low", "high", "max"]
        );
    }

    #[test]
    fn descriptor_exposes_typed_wire_capabilities_without_inventing_models() {
        let descriptor = openai_compat_descriptor("grok").unwrap();
        assert_eq!(descriptor.slug, "xai");
        assert_eq!(
            descriptor.endpoint_family,
            EndpointFamilyV1::OpenaiChatCompletions
        );
        assert!(descriptor.capabilities.streaming);
        // Aggregators carry no curated models (dynamic hosting catalogs — no invented facts).
        assert!(openai_compat_descriptor("together")
            .unwrap()
            .models
            .is_empty());
    }

    #[test]
    fn family_default_base_urls_match_the_catalog_descriptors() {
        // The single-source pin (design audit A1, the #196 drift class): the proxy's
        // `default_base_url`, the standalone env registrations, and both bindings' `provider()`
        // dispatch all consume `ProviderFamily::default_base_url()`. This pins those values to
        // the catalog descriptors — the drift it prevents is not hypothetical: the proxy's own
        // copy had Gemini without `/v1beta` (a default-config 404 on every call) and Cohere on
        // the legacy `api.cohere.ai` domain.
        for (slug, family) in [
            ("anthropic", crate::ProviderFamily::Anthropic),
            ("gemini", crate::ProviderFamily::Gemini),
            ("cohere", crate::ProviderFamily::Cohere),
            ("ollama", crate::ProviderFamily::Ollama),
        ] {
            let descriptor = provider_descriptor(slug).expect("curated family descriptor");
            assert_eq!(
                family.default_base_url(),
                descriptor.base_url,
                "family default for {slug} drifted from the catalog"
            );
        }
        // The compat families' fallback is the curated openai row; per-slug overrides come from
        // the catalog specs at resolve time.
        let openai = resolve_openai_compat_provider("openai").expect("curated openai spec");
        assert_eq!(
            crate::ProviderFamily::OpenAiCompat.default_base_url(),
            openai.base_url
        );
        assert_eq!(
            crate::ProviderFamily::OpenAiResponses.default_base_url(),
            openai.base_url
        );
    }

    #[test]
    fn inferflux_is_a_self_hosted_compat_slug_with_no_curated_lineup() {
        let spec = resolve_openai_compat_provider("inferflux").expect("inferflux spec");
        assert_eq!(spec.slug, "inferflux");
        assert_eq!(spec.base_url, "http://127.0.0.1:8080/v1");
        // Model ids are operator config on the InferFlux side (its registry.yaml), not
        // vendor facts — the catalog deliberately carries no lineup, same stance as the
        // aggregators above.
        let descriptor = provider_descriptor("inferflux").unwrap();
        assert_eq!(descriptor.slug, "inferflux");
        assert_eq!(
            descriptor.endpoint_family,
            EndpointFamilyV1::OpenaiChatCompletions
        );
        assert!(descriptor.models.is_empty());
    }

    #[test]
    fn session_affinity_header_names_are_owned_by_the_wire_catalog() {
        let inferflux = resolve_openai_compat_provider("inferflux").unwrap();
        assert_eq!(inferflux.session_header, Some("x-inferflux-session-id"));
        assert_eq!(
            inferflux.client_request_id_header,
            Some("x-inferflux-client-request-id")
        );
        // No other admitted vendor declares one — both facts are InferFlux-only today.
        for spec in OPENAI_COMPAT_PROVIDER_SPECS {
            if spec.slug != "inferflux" {
                assert_eq!(
                    spec.session_header, None,
                    "{} must not declare a session header",
                    spec.slug
                );
                assert_eq!(
                    spec.client_request_id_header, None,
                    "{} must not declare a correlation header",
                    spec.slug
                );
            }
            for name in [spec.session_header, spec.client_request_id_header]
                .into_iter()
                .flatten()
            {
                // Injection sites build headers at request time with `try_from`; pin that
                // every catalog-declared name is valid (a future uppercase entry would
                // otherwise be silently skipped per-request).
                assert!(
                    http::HeaderName::try_from(name).is_ok(),
                    "invalid declared header name: {name}"
                );
            }
            if let Some(name) = spec.request_id_header {
                assert!(
                    http::HeaderName::try_from(name).is_ok(),
                    "invalid request id header name: {name}"
                );
            }
            // The two injected request facts must never share a header name: the typed and
            // transparent planes both insert the session fact LAST (authoritative), so a
            // collision would make the planes emit different values for the same header.
            if let (Some(session), Some(correlation)) =
                (spec.session_header, spec.client_request_id_header)
            {
                assert_ne!(
                    session, correlation,
                    "{} declares one header name for both session affinity and correlation",
                    spec.slug
                );
            }
        }
    }

    #[test]
    fn provider_specific_header_names_are_owned_by_the_wire_catalog() {
        let descriptor = openai_compat_descriptor("openrouter").unwrap();
        assert_eq!(
            descriptor.extensions["header_options"]["site_url"],
            "HTTP-Referer"
        );
        assert_eq!(
            descriptor.extensions["header_options"]["site_name"],
            "X-Title"
        );
    }

    #[test]
    fn named_endpoints_and_new_admitted_aliases_are_owned_by_the_catalog() {
        let zai = provider_descriptor("zhipu").unwrap();
        assert_eq!(zai.slug, "zai");
        assert_eq!(
            zai.extensions["endpoint_options"]["coding"],
            "https://api.z.ai/api/coding/paas/v4"
        );
        assert_eq!(provider_descriptor("deepseek").unwrap().slug, "deepseek");
        assert_eq!(provider_descriptor("dashscope").unwrap().slug, "qwen");
        assert_eq!(provider_descriptor("alibaba").unwrap().slug, "qwen");
        assert_eq!(provider_descriptor("zhipuai").unwrap().slug, "zai");
        assert_eq!(provider_descriptor("zai-coding-plan").unwrap().slug, "zai");
    }

    #[test]
    fn native_descriptors_and_aliases_share_the_catalog() {
        let anthropic = provider_descriptor("claude").unwrap();
        assert_eq!(anthropic.slug, "anthropic");
        assert_eq!(
            anthropic.endpoint_family,
            EndpointFamilyV1::AnthropicMessages
        );
        assert!(anthropic.capabilities.tools);

        let gemini = provider_descriptor("google").unwrap();
        assert_eq!(gemini.slug, "gemini");
        assert!(gemini.capabilities.audio_input);
    }

    #[test]
    fn anthropic_catalog_admits_current_model_data() {
        let descriptor = provider_descriptor("anthropic").unwrap();
        let ids: Vec<&str> = descriptor.models.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&"claude-fable-5"));
        assert!(ids.contains(&"claude-opus-4-8"));
        assert!(ids.contains(&"claude-sonnet-5"));
        assert!(ids.contains(&"claude-haiku-4-5-20251001"));
        // Facts only — context window + max output; no pricing (measure-vs-price line held).
        let fable = descriptor
            .models
            .iter()
            .find(|m| m.id == "claude-fable-5")
            .unwrap();
        assert_eq!(fable.max_input_tokens, Some(1_000_000));
        assert_eq!(fable.max_output_tokens, Some(131_072));
        assert!(fable.extensions.contains_key("display_name"));
        // Unknown providers resolve to an empty catalog — Sandhi never invents model facts.
        assert!(native_models("unknown-provider").is_empty());
    }

    #[test]
    fn gemini_and_openai_catalogs_admit_current_model_data() {
        let gemini = provider_descriptor("google").unwrap();
        let g_ids: Vec<&str> = gemini.models.iter().map(|m| m.id.as_str()).collect();
        assert!(g_ids.contains(&"gemini-3-pro"));
        assert!(g_ids.contains(&"gemini-3-flash"));
        let g_pro = gemini
            .models
            .iter()
            .find(|m| m.id == "gemini-3-pro")
            .unwrap();
        assert_eq!(g_pro.max_input_tokens, Some(1_048_576));
        assert_eq!(g_pro.max_output_tokens, Some(65_536));

        let openai = provider_descriptor("openai").unwrap();
        let o_ids: Vec<&str> = openai.models.iter().map(|m| m.id.as_str()).collect();
        assert!(o_ids.contains(&"gpt-5"));
        assert!(o_ids.contains(&"gpt-5-chat-latest"));
        let gpt5 = openai.models.iter().find(|m| m.id == "gpt-5").unwrap();
        assert_eq!(gpt5.max_input_tokens, Some(400_000));
        assert_eq!(gpt5.max_output_tokens, Some(128_000));
        assert_eq!(
            gpt5.thinking.effort.as_ref().expect("GPT-5 effort").values,
            ["low", "medium", "high"]
        );

        // Aggregators stay deliberately empty (dynamic hosting catalogs — live discovery).
        assert!(provider_descriptor("openrouter").unwrap().models.is_empty());
        assert!(provider_descriptor("together").unwrap().models.is_empty());
        assert!(provider_descriptor("fireworks").unwrap().models.is_empty());
    }

    #[test]
    fn compat_vendor_catalogs_admit_curated_lineups() {
        // First-party vendors (and stable hosting flagships) carry curated model facts.
        for (slug, expected_id) in [
            ("xai", "grok-4-1-fast"),
            ("deepseek", "deepseek-flash"),
            ("deepseek", "deepseek-v4-pro"),
            ("mistral", "mistral-large-latest"),
            ("zai", "glm-4.6"),
            ("qwen", "qwen3-max"),
            ("groq", "llama-3.3-70b-versatile"),
            ("cerebras", "llama-3.3-70b"),
        ] {
            let descriptor = provider_descriptor(slug).unwrap();
            let ids: Vec<&str> = descriptor.models.iter().map(|m| m.id.as_str()).collect();
            assert!(ids.contains(&expected_id), "{slug} missing {expected_id}");
            for model in &descriptor.models {
                assert!(
                    model.extensions.contains_key("display_name"),
                    "{slug}/{} lacks display_name",
                    model.id
                );
                assert!(model.max_input_tokens.is_some());
            }

            let qwen = provider_descriptor("qwen").unwrap();
            let qwen = qwen
                .models
                .iter()
                .find(|model| model.id == "qwen3.7-plus")
                .unwrap();
            assert_eq!(qwen.max_input_tokens, Some(983_616));
            assert_eq!(qwen.max_output_tokens, Some(131_072));
            assert_eq!(qwen.default_temperature, None);
            assert!(qwen.capabilities.streaming);
            assert!(qwen.capabilities.tools);
            assert!(qwen.capabilities.parallel_tool_calls);
            assert!(qwen.capabilities.vision);
            assert!(!qwen.capabilities.audio_input);
            assert!(!qwen.capabilities.file_input);
            assert!(qwen.capabilities.structured_output);
            assert!(qwen.capabilities.reasoning);
            assert!(qwen.capabilities.prompt_cache_usage);
            assert_eq!(
                qwen.thinking.encoding,
                Some(ThinkingEncodingV1::QwenOpenaiChat)
            );
            assert!(qwen.thinking.can_disable);
            assert!(qwen.thinking.effort.is_none());
            assert_eq!(
                qwen.thinking.budget_tokens,
                Some(sandhi_core::ThinkingBudgetCapabilityV1 {
                    min: 1,
                    max: 262_144
                })
            );
            assert_eq!(qwen.thinking.sanitized().encoding, None);

            let zai = provider_descriptor("zai").unwrap();
            let zai = zai
                .models
                .iter()
                .find(|model| model.id == "glm-5.3")
                .unwrap();
            assert_eq!(zai.max_input_tokens, Some(1_000_000));
            assert_eq!(zai.max_output_tokens, Some(131_072));
            assert_eq!(zai.default_temperature, None);
            assert!(zai.capabilities.streaming);
            assert!(zai.capabilities.tools);
            assert!(zai.capabilities.parallel_tool_calls);
            assert!(!zai.capabilities.vision);
            assert!(!zai.capabilities.audio_input);
            assert!(!zai.capabilities.file_input);
            assert!(zai.capabilities.structured_output);
            assert!(zai.capabilities.reasoning);
            assert!(zai.capabilities.prompt_cache_usage);
            assert_eq!(
                zai.thinking.encoding,
                Some(ThinkingEncodingV1::ZaiOpenaiChat)
            );
            assert!(!zai.thinking.can_disable);
            assert_eq!(
                zai.thinking
                    .effort
                    .as_ref()
                    .map(|effort| (effort.values.clone(), effort.default.clone())),
                Some((
                    vec!["low".to_owned(), "high".to_owned(), "max".to_owned()],
                    Some("max".to_owned())
                ))
            );
            assert!(zai.thinking.budget_tokens.is_none());
            assert_eq!(zai.thinking.sanitized().encoding, None);

            // Z.AI documents the GLM-5.x family as reasoning-only: "thinking.type
            // only supports enabled; thinking cannot be disabled" (GLM-5.3-Flash
            // and GLM-5.4 model pages, docs.z.ai). The catalog must agree, or a
            // consumer's admitted "disable" would be silently ignored upstream.
            let zai = provider_descriptor("zai").unwrap();
            for (id, vision) in [("glm-5.3-flash", true), ("glm-5.4", true)] {
                let model = zai.models.iter().find(|model| model.id == id).unwrap();
                assert_eq!(model.max_input_tokens, Some(1_000_000));
                assert_eq!(model.max_output_tokens, Some(131_072));
                assert_eq!(model.default_temperature, None);
                assert_eq!(model.capabilities.vision, vision);
                assert!(model.capabilities.reasoning);
                assert!(model.capabilities.streaming);
                assert!(model.capabilities.tools);
                assert!(model.capabilities.structured_output);
                assert!(model.capabilities.prompt_cache_usage);
                assert_eq!(
                    model.thinking.encoding,
                    Some(ThinkingEncodingV1::ZaiOpenaiChat)
                );
                assert!(!model.thinking.can_disable);
                assert_eq!(
                    model
                        .thinking
                        .effort
                        .as_ref()
                        .map(|effort| (effort.values.clone(), effort.default.clone())),
                    Some((
                        vec!["low".to_owned(), "high".to_owned(), "max".to_owned()],
                        Some("max".to_owned())
                    ))
                );
                assert!(model
                    .thinking
                    .admits(&ThinkingRequestV1::enabled())
                    .is_err()); // an explicit control is required
                assert!(model
                    .thinking
                    .admits(&ThinkingRequestV1 {
                        enabled: true,
                        effort: Some("low".to_owned()),
                        budget_tokens: None,
                    })
                    .is_ok());
                assert_eq!(
                    model.thinking.admits(&ThinkingRequestV1 {
                        enabled: false,
                        effort: None,
                        budget_tokens: None,
                    }),
                    Err("model cannot disable thinking with additional controls".to_owned())
                );
            }
        }
        // Alias resolution reaches the same lineup.
        let grok = provider_descriptor("grok").unwrap();
        assert!(grok.models.iter().any(|m| m.id == "grok-4"));
        let deepseek = provider_descriptor("deepseek").unwrap();
        assert_eq!(
            deepseek
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            [
                "deepseek-chat",
                "deepseek-reasoner",
                "deepseek-flash",
                "deepseek-v4-pro"
            ]
        );
        for (id, vision) in [("deepseek-flash", true), ("deepseek-v4-pro", false)] {
            let model = deepseek.models.iter().find(|model| model.id == id).unwrap();
            assert_eq!(model.max_input_tokens, Some(1_048_576));
            assert_eq!(model.max_output_tokens, Some(393_216));
            assert_eq!(model.default_temperature, None);
            assert!(model.capabilities.tools);
            assert!(model.capabilities.streaming);
            assert!(model.capabilities.reasoning);
            assert!(model.capabilities.prompt_cache_usage);
            assert_eq!(model.capabilities.vision, vision);
            assert!(!model.capabilities.structured_output);
            assert!(!model.capabilities.parallel_tool_calls);
            assert!(model.aliases.is_empty());
            assert_eq!(
                model
                    .thinking
                    .effort
                    .as_ref()
                    .expect("effort capability")
                    .values
                    .clone(),
                ["low", "high", "max"]
            );
        }
        // Retained legacy snapshot: this increment does not requalify or retarget it.
        let reasoner = deepseek
            .models
            .iter()
            .find(|m| m.id == "deepseek-reasoner")
            .unwrap();
        assert!(!reasoner.capabilities.tools);
        assert!(reasoner.capabilities.reasoning);
    }
}
