//! 模型目录：从 provider 实时拉取的模型列表 + 按模型名推断的能力（是否可用于 Chat Completions、支持哪些 reasoning_effort）。
//! 推断表只是“尽力而为”：运行时若 OpenAI 返回 reasoning_effort 不支持，openai.rs 会解析错误信息自动降级并缓存。
use crate::types::ThinkingLevel::{self, *};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<i64>,
    /// 是否支持 reasoning_effort；`None` = 未知
    pub reasoning: Option<bool>,
    /// 推断出的可选推理强度（未知时为空）
    #[serde(default)]
    pub reasoning_efforts: Vec<ThinkingLevel>,
    /// 应用策略：完整目录中最高的三档
    #[serde(default)]
    pub allowed_efforts: Vec<ThinkingLevel>,
    #[serde(default)]
    pub default_effort: Option<ThinkingLevel>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningSupport {
    /// 明确不支持 reasoning_effort（如 gpt-4.1 / gpt-4o）
    Unsupported,
    /// 已知支持的取值
    Levels(&'static [ThinkingLevel]),
    /// 不认识的模型：照原样发送，失败时由运行时降级
    Unknown,
}

const GPT5: &[ThinkingLevel] = &[Minimal, Low, Medium, High];
const GPT51: &[ThinkingLevel] = &[Off, Low, Medium, High];
const GPT52P: &[ThinkingLevel] = &[Off, Low, Medium, High, Xhigh];
/// gpt-5.2-codex / gpt-5.3-codex（文档）。
const CODEX: &[ThinkingLevel] = &[Low, Medium, High, Xhigh];
const O_SERIES: &[ThinkingLevel] = &[Low, Medium, High];
const MEDIUM_ONLY: &[ThinkingLevel] = &[Medium];
const WITH_MAX: &[ThinkingLevel] = &[Off, Low, Medium, High, Xhigh, Max];
const FULL: &[ThinkingLevel] = &[Low, Medium, High, Xhigh, Max];
const NO_XHIGH: &[ThinkingLevel] = &[Low, Medium, High, Max];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortMechanism {
    OpenAiEffort,
    AnthropicAdaptiveEffort,
    AnthropicEffortWithBudget,
    AnthropicBudgetOnly,
    Unsupported,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffortCaps {
    /// Provider 的 low → high 顺序，不能对 Other 做字典序排序。
    pub levels: Vec<ThinkingLevel>,
    pub mechanism: EffortMechanism,
    pub default: Option<ThinkingLevel>,
    pub max_output: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffortResolution {
    pub requested: Option<ThinkingLevel>,
    pub effective: Option<ThinkingLevel>,
    pub adjusted: Option<String>,
}

/// 官方目录：https://developers.openai.com/api/docs/models/<id>
/// Claude：https://platform.claude.com/docs/en/build-with-claude/effort
/// https://platform.claude.com/docs/en/build-with-claude/adaptive-thinking
/// https://platform.claude.com/docs/en/build-with-claude/extended-thinking
pub fn effort_caps(provider_id: &str, model: &str) -> EffortCaps {
    use EffortMechanism::*;
    let m = base(model);
    if provider_id == "anthropic" {
        let m = m.rsplit_once('-').filter(|(_, date)| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit())).map_or(m, |(name, _)| name);
        let (levels, mechanism, max_output) = match m {
            "claude-fable-5-1" | "claude-mythos-5-1" | "claude-fable-5" | "claude-mythos-5" | "claude-opus-5-6" | "claude-opus-5-5" | "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7"
            | "claude-sonnet-5-6" | "claude-sonnet-5-5" | "claude-sonnet-5" | "claude-haiku-5-5" => (FULL, AnthropicAdaptiveEffort, 128000),
            "claude-opus-4-6" | "claude-sonnet-4-6" | "claude-mythos-preview" => (NO_XHIGH, AnthropicAdaptiveEffort, 128000),
            "claude-opus-4-5" => (O_SERIES, AnthropicEffortWithBudget, 64000),
            "claude-sonnet-4-5" | "claude-haiku-4-5" => (O_SERIES, AnthropicBudgetOnly, 64000),
            _ => (&[][..], Unknown, 64000),
        };
        let default = if levels.is_empty() {
            None
        } else if matches!(m, "claude-opus-5-6" | "claude-opus-5-5" | "claude-haiku-5-5") {
            Some(Medium)
        } else {
            Some(High)
        };
        return EffortCaps { levels: levels.to_vec(), mechanism, default, max_output: Some(max_output) };
    }
    let (levels, mechanism) = if provider_id == "openai" {
        match reasoning_support(m) {
            ReasoningSupport::Levels(levels) => (levels, OpenAiEffort),
            ReasoningSupport::Unsupported => (&[][..], Unsupported),
            ReasoningSupport::Unknown => (&[][..], Unknown),
        }
    } else {
        (&[][..], Unknown)
    };
    let default = if mechanism != OpenAiEffort {
        None
    } else {
        match m {
            "gpt-5.5" | "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" | "gpt-6-luna" | "gpt-6-sol" | "gpt-6.1-sol" | "gpt-6.1-terra" | "gpt-6.2-sol" => Some(Medium),
            "gpt-6.3-astra" => Some(Xhigh),
            "gpt-5.1" | "gpt-5.2" | "gpt-5.4" | "gpt-5.4-mini" | "gpt-5.4-nano" => Some(Off),
            _ => None,
        }
    };
    EffortCaps { levels: levels.to_vec(), mechanism, default, max_output: None }
}

pub fn allowed_efforts(caps: &EffortCaps) -> Vec<ThinkingLevel> {
    caps.levels[caps.levels.len().saturating_sub(3)..].to_vec()
}

/// 模型自带的优先默认推理强度：仅 gpt-6.3-astra 为 `xhigh`（按用户要求）。
/// 会话层在调用方没有显式指定 `--effort` / `reasoningEffort` 时使用它，优先于 profile / 全局的 `reasoningEffort`。
pub fn preferred_default_effort(provider_id: &str, model: &str) -> Option<ThinkingLevel> {
    (provider_id == "openai" && base(model) == "gpt-6.3-astra").then_some(Xhigh)
}

/// 解析推理强度；有调整时记一次 warn。供会话/请求层（hub）使用，每次解析只应在这一层报告。
pub fn resolve_effort(provider_id: &str, model: &str, requested: Option<ThinkingLevel>) -> EffortResolution {
    let result = resolve_effort_quiet(provider_id, model, requested);
    if let Some(reason) = &result.adjusted {
        tracing::warn!(provider = provider_id, model, requested = ?requested, effective = ?result.effective, reason, "reasoning effort adjusted");
    }
    result
}

/// 与 [`resolve_effort`] 结果相同，但调整只记 debug。provider 构造请求时的二次解析用它，避免与 hub 重复 warn。
pub fn resolve_effort_quiet(provider_id: &str, model: &str, requested: Option<ThinkingLevel>) -> EffortResolution {
    let result = resolve_effort_inner(provider_id, model, requested);
    if let Some(reason) = &result.adjusted {
        tracing::debug!(provider = provider_id, model, requested = ?requested, effective = ?result.effective, reason, "reasoning effort adjusted (request)");
    }
    result
}

fn resolve_effort_inner(provider_id: &str, model: &str, requested: Option<ThinkingLevel>) -> EffortResolution {
    let caps = effort_caps(provider_id, model);
    let mut result = EffortResolution { requested, effective: requested, adjusted: None };
    if let Some(level) = requested {
        let allowed = allowed_efforts(&caps);
        match caps.mechanism {
            EffortMechanism::Unknown => {}
            EffortMechanism::Unsupported => {
                result.effective = None;
                result.adjusted = Some("model does not support reasoning effort".into());
            }
            _ if !allowed.contains(&level) => {
                // 在完整列表中的位置是未知名称唯一的排序依据。
                result.effective = if level.rank_in(&caps.levels).is_some() { allowed.first().copied() } else { level.nearest_in(&allowed).or_else(|| allowed.last().copied()) };
                result.adjusted = Some(if matches!(level, Other(_)) && level.rank_in(&caps.levels).is_none() { "unknown level" } else { "clamped to allowed top-three levels" }.into());
            }
            _ => {}
        }
    }
    result
}

/// 未知模型的保守默认上下文窗口（token）。
pub const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

/// 模型的上下文窗口（输入 + 输出，token），用于自动压缩阈值。取保守值；profile 的 `contextWindow` 可覆盖。
/// - Claude：已列出的 4.x / 5.x 都按 200k（1M 上下文需要 beta 头，这里不假定）；
/// - gpt-6.2-astra / gpt-6.2-sol / gpt-6.3-astra：1,050,000；其它 gpt-5.x / gpt-6.x：400k；
/// - gpt-4.1：1M（按 1,000,000 计）；gpt-4o / o 系列：128k / 200k；
/// - 其它（含 faux）：128k。
pub fn context_window(provider_id: &str, model: &str) -> u64 {
    let m = base(model);
    if provider_id == "anthropic" || m.starts_with("claude-") {
        return 200_000;
    }
    if matches!(m, "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6.3-astra") {
        return 1_050_000;
    }
    if m.starts_with("gpt-6") || m.starts_with("gpt-5") {
        return 400_000;
    }
    if m.starts_with("gpt-4.1") {
        return 1_000_000;
    }
    if m.len() > 1 && m.starts_with('o') && m.as_bytes()[1].is_ascii_digit() {
        return 200_000;
    }
    DEFAULT_CONTEXT_WINDOW
}

/// 去掉日期快照后缀（`-2025-08-07`）。
fn base(id: &str) -> &str {
    let b = id.as_bytes();
    if id.len() > 11 && b[id.len() - 11] == b'-' && id[id.len() - 10..].chars().enumerate().all(|(i, c)| if i == 4 || i == 7 { c == '-' } else { c.is_ascii_digit() }) {
        &id[..id.len() - 11]
    } else {
        id
    }
}

/// `api: auto` 时的选择（2026-10 实测）：gpt-5.4 及以后、gpt-6.x、o 系列在 Chat Completions 上
/// 不能同时用函数工具和 reasoning_effort，所以走 Responses API；其余（含非 OpenAI 的兼容服务）走 Chat Completions。
pub fn default_api(model: &str) -> crate::types::Api {
    use crate::types::Api;
    let m = base(model);
    if m.starts_with("gpt-6") || (m.len() > 1 && m.starts_with('o') && m.as_bytes()[1].is_ascii_digit()) {
        return Api::Responses;
    }
    if let Some(rest) = m.strip_prefix("gpt-5.") {
        let minor: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if minor.parse::<u32>().is_ok_and(|n| n >= 4) {
            return Api::Responses;
        }
    }
    Api::Chat
}

/// 带日期的快照：`-YYYY-MM-DD` 或老式的 `-MMDD`（如 gpt-4-0613）。
pub fn is_snapshot(id: &str) -> bool {
    let four = id.len() > 5 && id.as_bytes()[id.len() - 5] == b'-' && id[id.len() - 4..].chars().all(|c| c.is_ascii_digit());
    base(id) != id || four
}

/// /v1/models 仍会返回、但调用时已提示 deprecated 的模型（2026-10 实测），默认列表里隐藏。
pub fn is_deprecated(id: &str) -> bool {
    matches!(id, "o1" | "o3-mini" | "o4-mini") || id.ends_with("-chat-latest")
}

/// 按模型名推断 reasoning_effort 支持情况（2026-10 实测，2026-11-02 用 probe-efforts 对全部账号模型复测）。
pub fn reasoning_support(model: &str) -> ReasoningSupport {
    let m = base(model);
    if m.starts_with("gpt-4") || m.starts_with("gpt-3.5") || m.starts_with("chatgpt-4o") {
        return ReasoningSupport::Unsupported;
    }
    if m == "chat-latest" {
        return ReasoningSupport::Levels(MEDIUM_ONLY);
    }
    if m.len() > 1 && m.starts_with('o') && m.as_bytes()[1].is_ascii_digit() {
        return ReasoningSupport::Levels(O_SERIES);
    }
    match m {
        "gpt-5" | "gpt-5-mini" | "gpt-5-nano" => ReasoningSupport::Levels(GPT5),
        "gpt-5.1" => ReasoningSupport::Levels(GPT51),
        "gpt-5.2" | "gpt-5.4" | "gpt-5.4-mini" | "gpt-5.4-nano" | "gpt-5.5" => ReasoningSupport::Levels(GPT52P),
        "gpt-5.2-codex" | "gpt-5.3-codex" => ReasoningSupport::Levels(CODEX),
        "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" | "gpt-6-sol" | "gpt-6-luna" | "gpt-6.1-terra" => ReasoningSupport::Levels(WITH_MAX),
        "gpt-6-astra" | "gpt-6.1-sol" | "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6.3-astra" => ReasoningSupport::Levels(FULL),
        _ => ReasoningSupport::Unknown,
    }
}

/// 能否用 Chat Completions 对话（排除 embedding / 语音 / 图像 / realtime / 仅 Responses API 的 codex、pro、deep-research 等）。
pub fn is_chat_model(id: &str) -> bool {
    if id.starts_with("claude-") {
        return true;
    }
    let chat_prefix = id.starts_with("gpt-") || id.starts_with("chatgpt-") || id == "chat-latest" || (id.len() > 1 && id.starts_with('o') && id.as_bytes()[1].is_ascii_digit());
    const EXCLUDE: &[&str] = &[
        "embedding",
        "tts",
        "whisper",
        "transcribe",
        "audio",
        "realtime",
        "image",
        "search",
        "moderation",
        "instruct",
        "codex",
        "-pro",
        "deep-research",
        "computer-use",
        "live",
        "translate",
        "dall-e",
        "sora",
    ];
    chat_prefix && !EXCLUDE.iter().any(|x| id.contains(x)) && !is_deprecated(id)
}

pub fn info_for(id: String, owned_by: Option<String>, created: Option<i64>) -> ModelInfo {
    let caps = effort_caps(if id.starts_with("claude-") || owned_by.as_deref() == Some("anthropic") { "anthropic" } else { "openai" }, &id);
    let reasoning = match caps.mechanism {
        EffortMechanism::Unsupported => Some(false),
        EffortMechanism::Unknown => None,
        _ => Some(true),
    };
    ModelInfo { id, owned_by, created, reasoning, allowed_efforts: allowed_efforts(&caps), default_effort: caps.default, reasoning_efforts: caps.levels }
}

/// 模型白名单匹配：精确匹配，或 `*` 通配（如 `gpt-5*`、`*-mini`）。
pub fn model_matches(pattern: &str, model: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == model,
        Some((pre, post)) => model.len() >= pre.len() + post.len() && model.starts_with(pre) && model.ends_with(post),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn context_windows_are_conservative() {
        assert_eq!(context_window("anthropic", "claude-opus-5-5"), 200_000);
        assert_eq!(context_window("anthropic", "claude-fable-5-1-20260101"), 200_000);
        assert_eq!(context_window("openai", "gpt-6.1-sol"), 400_000);
        for model in ["gpt-6.2-astra", "gpt-6.2-sol", "gpt-6.2-astra-2026-11-17", "gpt-6.2-sol-2026-11-17", "gpt-6.3-astra", "gpt-6.3-astra-2026-12-11"] {
            assert_eq!(context_window("openai", model), 1_050_000);
        }
        assert_eq!(context_window("openai", "gpt-5-2025-08-07"), 400_000);
        assert_eq!(context_window("openai", "gpt-4.1"), 1_000_000);
        assert_eq!(context_window("openai", "o3"), 200_000);
        assert_eq!(context_window("faux", "faux"), DEFAULT_CONTEXT_WINDOW);
    }

    #[test]
    fn claude_models_are_chat_models() {
        for id in ["claude-sonnet-4-20250514", "claude-3-7-sonnet-20250219", "claude-opus-4-6"] {
            assert!(is_chat_model(id));
            assert!(!is_deprecated(id));
            assert!(!is_snapshot(id)); // Anthropic dated IDs must remain visible in the default catalogue.
        }
    }

    #[test]
    fn catalog_and_defaults() {
        for (models, levels, default) in [
            ("gpt-5 gpt-5-mini gpt-5-nano", GPT5, None),
            ("gpt-5.1", GPT51, Some(Off)),
            ("gpt-5.2 gpt-5.4 gpt-5.4-mini gpt-5.4-nano", GPT52P, Some(Off)),
            ("gpt-5.5", GPT52P, Some(Medium)),
            ("gpt-5.2-codex gpt-5.3-codex", CODEX, None),
            ("gpt-5.6-sol gpt-5.6-terra gpt-5.6-luna gpt-6-sol gpt-6-luna gpt-6.1-terra", WITH_MAX, Some(Medium)),
            ("gpt-6-astra", FULL, None),
            ("gpt-6.1-sol gpt-6.2-sol", FULL, Some(Medium)),
            ("gpt-6.2-astra", FULL, None),
            ("gpt-6.3-astra", FULL, Some(Xhigh)),
            // o3：2026-11-02 实测只接受 low/medium/high（xhigh/max 返回 400）。
            ("o1 o3 o4-mini", O_SERIES, None),
            ("chat-latest", MEDIUM_ONLY, None),
        ] {
            for model in models.split_whitespace() {
                for model in [model.to_string(), format!("{model}-2026-10-01")] {
                    let caps = effort_caps("openai", &model);
                    assert_eq!(caps.levels, levels, "{model}");
                    assert_eq!(caps.default, default, "{model}");
                    assert_eq!(caps.mechanism, EffortMechanism::OpenAiEffort);
                }
            }
        }
        for (models, levels, mechanism, max_output) in [
            (
                "claude-fable-5-1 claude-mythos-5-1 claude-fable-5 claude-mythos-5 claude-opus-5-6 claude-opus-5-5 claude-opus-5 claude-opus-4-8 claude-opus-4-7 claude-sonnet-5-6 claude-sonnet-5-5 claude-sonnet-5 claude-haiku-5-5",
                FULL,
                EffortMechanism::AnthropicAdaptiveEffort,
                128000,
            ),
            ("claude-opus-4-6 claude-sonnet-4-6 claude-mythos-preview", NO_XHIGH, EffortMechanism::AnthropicAdaptiveEffort, 128000),
            ("claude-opus-4-5", O_SERIES, EffortMechanism::AnthropicEffortWithBudget, 64000),
            ("claude-sonnet-4-5 claude-haiku-4-5", O_SERIES, EffortMechanism::AnthropicBudgetOnly, 64000),
        ] {
            for model in models.split_whitespace() {
                for id in [model.to_string(), format!("{model}-20251101")] {
                    let caps = effort_caps("anthropic", &id);
                    assert_eq!(caps.levels, levels, "{id}");
                    assert_eq!(caps.mechanism, mechanism);
                    assert_eq!(caps.max_output, Some(max_output));
                    assert_eq!(caps.default, Some(if matches!(model, "claude-opus-5-6" | "claude-opus-5-5" | "claude-haiku-5-5") { Medium } else { High }));
                    let info = info_for(id, Some("anthropic".into()), None);
                    assert_eq!(info.reasoning_efforts, levels);
                    assert_eq!(info.allowed_efforts, allowed_efforts(&caps));
                    assert_eq!(info.default_effort, caps.default);
                }
            }
        }
        for model in ["gpt-5.9", "gpt-6-future", "llama"] {
            assert_eq!(effort_caps("openai", model).mechanism, EffortMechanism::Unknown);
        }
        assert_eq!(effort_caps("anthropic", "claude-future").max_output, Some(64000));
        assert_eq!(effort_caps("anthropic", "claude-future").mechanism, EffortMechanism::Unknown);
    }

    #[test]
    fn top_three_resolution() {
        for (provider, model, requested, effective) in [
            ("openai", "gpt-5", Minimal, Low),
            ("openai", "gpt-5", Off, Low),
            ("openai", "gpt-6-astra", Low, High),
            ("openai", "gpt-5.4", Low, Medium),
            ("anthropic", "claude-sonnet-4-6", Low, Medium),
            ("anthropic", "claude-sonnet-4-6", Xhigh, Max),
            ("anthropic", "claude-haiku-4-5-20251001", Max, High),
            ("openai", "chat-latest", Max, Medium),
            ("openai", "gpt-5", Other("ultra"), High),
        ] {
            let result = resolve_effort(provider, model, Some(requested));
            assert_eq!(result.requested, Some(requested));
            assert_eq!(result.effective, Some(effective), "{model}");
            assert!(result.adjusted.is_some());
        }
        assert_eq!(resolve_effort("openai", "gpt-5", Some(Other("ultra"))).adjusted.as_deref(), Some("unknown level"));
        assert_eq!(resolve_effort("openai", "gpt-5", Some(Minimal)).adjusted.as_deref(), Some("clamped to allowed top-three levels"));
        assert_eq!(resolve_effort("anthropic", "claude-sonnet-4-6", Some(Xhigh)).adjusted.as_deref(), Some("clamped to allowed top-three levels"));
        // 已在允许范围内：不调整
        for (provider, model, level) in [("openai", "gpt-6-astra", Max), ("openai", "gpt-5", Low), ("anthropic", "claude-sonnet-5-5", Xhigh), ("anthropic", "claude-opus-4-5-20251101", Medium)] {
            assert_eq!(resolve_effort(provider, model, Some(level)), EffortResolution { requested: Some(level), effective: Some(level), adjusted: None });
        }
        for provider in ["openai", "anthropic", "faux"] {
            let result = resolve_effort(provider, "future", Some(Other("ultra")));
            assert_eq!(result.effective, result.requested);
            assert!(result.adjusted.is_none());
        }
        for model in ["gpt-4.1", "gpt-3.5-turbo"] {
            let result = resolve_effort("openai", model, Some(Max));
            assert_eq!(result.effective, None);
            assert!(result.adjusted.is_some());
        }
        for (provider, model) in [("openai", "gpt-5"), ("openai", "gpt-4.1"), ("anthropic", "claude-sonnet-5-5")] {
            assert_eq!(resolve_effort(provider, model, None), EffortResolution { requested: None, effective: None, adjusted: None });
        }
        assert_eq!(allowed_efforts(&effort_caps("openai", "gpt-6-astra")), [High, Xhigh, Max]);
        assert_eq!(allowed_efforts(&effort_caps("anthropic", "claude-sonnet-4-6")), [Medium, High, Max]);
        let caps = EffortCaps { levels: vec![Off, Minimal], mechanism: EffortMechanism::OpenAiEffort, default: None, max_output: None };
        assert_eq!(allowed_efforts(&caps), [Off, Minimal]);
    }

    #[test]
    fn gpt_6_3_astra_defaults_to_xhigh() {
        for model in ["gpt-6.3-astra", "gpt-6.3-astra-2026-12-11"] {
            assert_eq!(reasoning_support(model), ReasoningSupport::Levels(FULL));
            let caps = effort_caps("openai", model);
            assert_eq!(caps.levels, FULL);
            assert_eq!(allowed_efforts(&caps), [High, Xhigh, Max]);
            assert_eq!(caps.default, Some(Xhigh));
            assert_eq!(preferred_default_effort("openai", model), Some(Xhigh));
            assert_eq!(context_window("openai", model), 1_050_000);
            assert_eq!(default_api(model), crate::types::Api::Responses);
            for level in [High, Xhigh, Max] {
                let r = resolve_effort_quiet("openai", model, Some(level));
                assert_eq!((r.effective, r.adjusted), (Some(level), None));
            }
        }
        assert_eq!(preferred_default_effort("anthropic", "gpt-6.3-astra"), None);
        for model in ["gpt-6.2-astra", "gpt-6.2-sol", "gpt-6.1-sol", "gpt-6-astra"] {
            assert_eq!(preferred_default_effort("openai", model), None, "{model}");
        }
        assert_eq!(preferred_default_effort("openai", "gpt-6.3-astra-healthcare"), None);
    }

    #[test]
    fn claude_5_6_models() {
        for (model, default) in [("claude-opus-5-6", Medium), ("claude-sonnet-5-6", High)] {
            for id in [model.to_string(), format!("{model}-20261221")] {
                let caps = effort_caps("anthropic", &id);
                assert_eq!(caps.levels, FULL, "{id}");
                assert_eq!(caps.mechanism, EffortMechanism::AnthropicAdaptiveEffort);
                assert_eq!(allowed_efforts(&caps), [High, Xhigh, Max]);
                assert_eq!(caps.default, Some(default), "{id}");
                assert_eq!(caps.max_output, Some(128000));
                assert_eq!(context_window("anthropic", &id), 200_000);
                for level in [High, Xhigh, Max] {
                    assert_eq!(resolve_effort_quiet("anthropic", &id, Some(level)).effective, Some(level));
                }
            }
        }
    }

    #[test]
    fn capabilities() {
        assert_eq!(reasoning_support("gpt-4.1-mini"), ReasoningSupport::Unsupported);
        assert_eq!(reasoning_support("gpt-5-mini-2025-08-07"), ReasoningSupport::Levels(GPT5));
        assert_eq!(reasoning_support("gpt-5.1"), ReasoningSupport::Levels(GPT51));
        assert_eq!(reasoning_support("gpt-5.4-mini"), ReasoningSupport::Levels(GPT52P));
        assert_eq!(reasoning_support("o4-mini"), ReasoningSupport::Levels(O_SERIES));
        assert_eq!(reasoning_support("gpt-6-sol"), ReasoningSupport::Levels(WITH_MAX));
        assert!(is_chat_model("gpt-5.4-mini") && is_chat_model("o3") && is_chat_model("gpt-4.1"));
        assert!(!is_chat_model("gpt-5.3-codex") && !is_chat_model("text-embedding-3-small") && !is_chat_model("gpt-5.5-pro") && !is_chat_model("gpt-realtime"));
        assert!(is_snapshot("gpt-4.1-2025-04-14") && !is_snapshot("gpt-4.1"));
        use crate::types::Api;
        assert_eq!(default_api("gpt-5.4-mini"), Api::Responses);
        assert_eq!(default_api("gpt-6-astra"), Api::Responses);
        assert_eq!(default_api("o3"), Api::Responses);
        assert_eq!(default_api("gpt-5.2"), Api::Chat);
        assert_eq!(default_api("gpt-5-mini"), Api::Chat);
        assert_eq!(default_api("gpt-4.1"), Api::Chat);
        assert_eq!(default_api("llama3"), Api::Chat);
        assert!(is_snapshot("gpt-4-0613") && !is_snapshot("gpt-3.5-turbo-16k") && !is_chat_model("o4-mini") && !is_chat_model("gpt-5.2-chat-latest") && is_chat_model("chat-latest"));
        assert!(model_matches("gpt-5*", "gpt-5.4-mini") && model_matches("*-mini", "gpt-4.1-mini") && !model_matches("gpt-5*", "gpt-4.1"));
        assert_eq!(Off.nearest_in(GPT5), Some(Minimal));
        assert_eq!(Minimal.nearest_in(GPT51), Some(Low));
        assert_eq!(Off.nearest_in(CODEX), Some(Low));
        assert_eq!(Xhigh.nearest_in(GPT5), Some(High));
    }
}
