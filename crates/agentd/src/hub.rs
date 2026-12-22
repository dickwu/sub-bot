use crate::accounts::{AccountKey, AccountSlot, Cooldowns, FailoverProvider};
use crate::routing::{Depth, Routing};
use crate::workdir::{resolve_cwd, CwdError, ResolvedCwd};
use crate::{
    config::{AccountConfig, Client, Config, Profile, ResolvedTarget},
    issues::{IssueEvent, IssueScope, Reporter, Severity},
    webhook::{DeliveryState, DeliveryStatus, RetryPolicy, WebhookTarget},
};
use agent_ai::keychain::{KeychainReader, SystemKeychain, TimedKeychain};
use agent_ai::secrets::{load_account_key, AccountKeySpec, KeyLoadError, ManagedStore, ProviderKey, DEFAULT_ACCOUNT};
use agent_ai::{
    anthropic::AnthropicProvider,
    faux::FauxProvider,
    openai::{OpenAiOptions, OpenAiProvider},
    EffortResolution, Message, ModelInfo, Provider, ThinkingLevel,
};
use agent_core::{Agent, AgentEvent, AgentTool, Emit, LoopConfig, Shared};
use agent_session::{Session, SessionMeta};
use agent_tools::{preset, CallbackTool, CallerToolSpec, ToolContext, ToolRegistry};
use anyhow::{bail, Result};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// 一个会话 = 一个 Agent + 可选 JSONL 持久化，归属于创建它的 client（会话隔离）。
pub struct SessionHandle {
    pub id: String,
    pub owner: String,
    pub profile: String,
    /// 会话账号（请求或 profile 解析出的主账号；failover 实际使用的账号见消息的 `account`）
    pub account: String,
    pub cwd: PathBuf,
    pub session_root: PathBuf,
    pub agent: Arc<Agent>,
    pub issues: Arc<Reporter>,
    issue_targets: Vec<ResolvedTarget>,
    /// 到目前为止提交过的消息数，用来判断“之后有没有新的提交”。
    pub(crate) run_generation: std::sync::atomic::AtomicU64,
    claims: Mutex<RunClaims>,
    caller_tools: Vec<String>,
    observing: AtomicBool,
    /// 运行期可变状态（推理强度、路由、issue scope），与 Agent 的 before_run hook 共享
    pub(crate) dynamic: Arc<SessionDynamic>,
    /// JSONL 持久化 + 压缩（与 Agent 的 ContextHooks 共享），见 sessions.rs
    pub(crate) hooks: Arc<crate::sessions::SessionHooks>,
    pub(crate) last_activity: Mutex<Instant>,
    idle_ttl: Duration,
    pub(crate) ephemeral: bool,
}

pub use agent_core::Disposition;

/// 最近一次 run 的编号，以及还需要它的提交数。
#[derive(Default)]
struct RunClaims {
    run: u64,
    open: usize,
    /// 会话已经离开内存，不再启动新的 run
    closed: bool,
}

impl RunClaims {
    fn next_run(&mut self) {
        self.run += 1;
        self.open = 0;
    }
}

/// 一次提交的结果。
pub struct Submission {
    pub disposition: Disposition,
    /// 从这次提交开始的事件，见 [`Agent::submit_with`]
    pub events: tokio::sync::broadcast::Receiver<AgentEvent>,
    /// 处理这次提交的 run，见 [`SessionHandle::abandon_run`]
    pub run: u64,
}

type ModelsCache = tokio::sync::Mutex<BTreeMap<AccountKey, (Instant, Vec<ModelInfo>)>>;
const MODELS_CACHE_TTL: Duration = Duration::from_secs(600);

/// provider 模型目录（按 provider+account 缓存 10 分钟），供 /v1/models 与 `latest:` 别名解析共用。
async fn cached_models(cache: &ModelsCache, key: &AccountKey, provider: &dyn Provider) -> Result<Vec<ModelInfo>> {
    let mut cache = cache.lock().await;
    if let Some((_, models)) = cache.get(key).filter(|(t, _)| t.elapsed() < MODELS_CACHE_TTL) {
        return Ok(models.clone());
    }
    let models = provider.list_models().await.map_err(|e| anyhow::anyhow!("provider {}: {e}", key.label()))?;
    cache.insert(key.clone(), (Instant::now(), models.clone()));
    Ok(models)
}

#[derive(Debug, Clone, PartialEq)]
pub struct EffortChange {
    pub requested: Option<ThinkingLevel>,
    pub effective: Option<ThinkingLevel>,
    pub adjusted: Option<String>,
    pub allowed: Vec<ThinkingLevel>,
}

impl EffortChange {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({"requested": self.requested, "effective": self.effective, "adjusted": self.adjusted, "allowedEfforts": self.allowed})
    }
}

/// 会话里运行期可变的部分。不引用 Agent / Hub，因此可以放进 Agent 的 before_run hook 而不形成循环引用。
pub(crate) struct SessionDynamic {
    pub(crate) session_id: String,
    pub(crate) provider_id: String,
    /// 会话主账号（模型目录缓存键）
    account_key: AccountKey,
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) model: Shared<String>,
    pub(crate) reasoning: Shared<Option<ThinkingLevel>>,
    /// (调用方请求的推理强度, 调整原因)
    pub(crate) effort: Mutex<(Option<ThinkingLevel>, Option<String>)>,
    pub(crate) routing: Mutex<Routing>,
    /// 配置的深度模型（可能是 `latest:<prefix>` 别名）
    deep_spec: Option<String>,
    router_model: String,
    catalog: Arc<ModelsCache>,
    pub(crate) issues: Arc<Reporter>,
    pub(crate) issue_scope: Mutex<IssueScope>,
    /// 最近一次成功调用实际使用的 (API, 推理强度)；推理强度变化后清空
    last_call: Mutex<Option<(Option<agent_ai::Api>, Option<ThinkingLevel>)>>,
    /// 已收到过 prompt：此后 depth 不能再修改，路由不再改变
    pub(crate) prompted: AtomicBool,
    /// 最近一次 warn 过的推理强度调整 (模型, 请求值)，避免同一调整重复 warn
    effort_warned: Mutex<Option<(String, Option<ThinkingLevel>)>>,
    /// 本会话的 LLM 流参数（主调用、路由分类、压缩摘要共用）
    pub(crate) llm: LlmSettings,
}

/// 会话的流空闲超时与重试次数（创建时解析一次）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LlmSettings {
    /// 实际生效的流空闲超时（秒）：请求 > profile > 账号 > provider > 全局
    pub(crate) stream_idle_timeout_secs: u64,
    /// 请求 / profile 级覆盖（作为 `Request.stream_idle_timeout` 发送）；None ⇒ 每个账号实例用自己的默认值（failover 账号也一样）
    pub(crate) stream_idle_timeout_override: Option<Duration>,
    /// 实际生效的重试次数：请求 > profile > 全局
    pub(crate) llm_max_retries: u32,
}

impl SessionDynamic {
    fn allowed_efforts(&self) -> Vec<ThinkingLevel> {
        agent_ai::allowed_efforts(&agent_ai::effort_caps(&self.provider_id, &self.model.get()))
    }

    /// 按当前模型解析推理强度并写入会话；返回解析结果和实际值是否变化。
    pub(crate) fn apply_effort(&self, requested: Option<ThinkingLevel>) -> (EffortResolution, bool) {
        let model = self.model.get();
        let resolution = agent_ai::resolve_effort(&self.provider_id, &model, requested);
        // 调整只在会话层 warn，且同一 (模型, 请求值) 只报一次（创建与路由都会解析；provider 内部的二次解析只记 debug）。
        if let Some(reason) = &resolution.adjusted {
            let mut warned = self.effort_warned.lock().unwrap();
            if warned.as_ref() != Some(&(model.clone(), requested)) {
                tracing::warn!(session_id = %self.session_id, provider = %self.provider_id, model = %model, requested = ?requested, effective = ?resolution.effective, reason = %reason, "reasoning effort adjusted");
                *warned = Some((model, requested));
            }
        }
        *self.effort.lock().unwrap() = (requested, resolution.adjusted.clone());
        let changed = self.reasoning.set(resolution.effective) != resolution.effective;
        if changed {
            *self.last_call.lock().unwrap() = None;
        }
        (resolution, changed)
    }

    fn effort_event(&self, r: &EffortResolution) -> AgentEvent {
        tracing::info!(session_id = %self.session_id, requested = r.requested.map(|l| l.as_str()).unwrap_or("-"), effective = r.effective.map(|l| l.as_str()).unwrap_or("-"), "reasoning effort changed");
        AgentEvent::EffortChanged { requested: r.requested, effective: r.effective, adjusted: r.adjusted.clone() }
    }

    pub(crate) fn set_model(&self, model: String) {
        self.issue_scope.lock().unwrap().model = Some(model.clone());
        self.model.set(model);
    }

    /// 第一次 prompt 之前的同步规划：standard/deep（固定 id）直接生效，auto 与 `latest:` 别名在第一次 run 前决定。
    fn plan(&self) {
        let model = {
            let mut r = self.routing.lock().unwrap();
            if r.decided || r.explicit {
                return;
            }
            let (model, reason) = match (r.depth, self.deep_spec.as_deref()) {
                (Depth::Standard, _) => (r.base_model.clone(), "depth standard".to_string()),
                (Depth::Deep, None) => (r.base_model.clone(), "no deepModel configured; using base model".into()),
                (Depth::Deep, Some(spec)) if spec.starts_with("latest:") => (r.base_model.clone(), "pending: deep model alias resolves at first prompt".into()),
                (Depth::Deep, Some(spec)) => (spec.to_string(), "depth deep".into()),
                (Depth::Auto, _) => (r.base_model.clone(), "pending: classified at first prompt".into()),
            };
            r.model = model.clone();
            r.reason = reason;
            model
        };
        self.set_model(model);
    }

    async fn deep_model(&self) -> std::result::Result<String, String> {
        let spec = self.deep_spec.as_deref().ok_or_else(|| "no deepModel configured".to_string())?;
        let Some(prefix) = spec.strip_prefix("latest:") else { return Ok(spec.to_string()) };
        let models = cached_models(&self.catalog, &self.account_key, &*self.provider).await.map_err(|e| format!("cannot list models: {e}"))?;
        let resolved = crate::routing::resolve_latest(prefix, models.iter().map(|m| m.id.as_str())).ok_or_else(|| format!("no model matches {spec}"))?;
        tracing::info!(alias = spec, resolved = %resolved, "deep model alias resolved");
        Ok(resolved)
    }

    /// 每次 run 开始前调用；只有第一次真正路由。
    async fn route_first_run(self: Arc<Self>, messages: Vec<Message>, emit: Emit) {
        let (depth, explicit, base, current) = {
            let mut r = self.routing.lock().unwrap();
            if r.decided {
                return;
            }
            r.decided = true;
            (r.depth, r.explicit, r.base_model.clone(), r.model.clone())
        };
        let mut usage = None;
        let mut resolved_deep = None;
        let (model, reason, auto) = if explicit {
            (current, "explicit model".to_string(), false)
        } else {
            match depth {
                Depth::Standard => (base, "depth standard".to_string(), false),
                Depth::Deep => match self.deep_model().await {
                    Ok(m) => {
                        resolved_deep = Some(m.clone());
                        (m, "depth deep".into(), false)
                    }
                    Err(e) => (base, format!("deep model unavailable ({e}); using base model"), false),
                },
                Depth::Auto if self.deep_spec.is_none() => (base, "no deepModel configured; using base model".into(), false),
                Depth::Auto => {
                    let task = messages
                        .iter()
                        .filter_map(|m| match m {
                            Message::User { content, .. } => {
                                Some(content.iter().filter_map(|c| if let agent_ai::Content::Text { text } = c { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join("\n"))
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    let (result, router_usage) = crate::routing::classify(&*self.provider, &self.router_model, &task, self.llm.stream_idle_timeout_override).await;
                    usage = router_usage;
                    match result {
                        Ok(c) if c.deep => match self.deep_model().await {
                            Ok(m) => {
                                resolved_deep = Some(m.clone());
                                (m, format!("router: {}", c.reason), true)
                            }
                            Err(e) => (base, format!("router chose deep but deep model unavailable ({e}); using base model"), true),
                        },
                        Ok(c) => (base, format!("router: {}", c.reason), true),
                        Err(e) => {
                            let scope = self.issue_scope.lock().unwrap().clone();
                            self.issues.report(
                                IssueEvent::new(Severity::Warn, "routing_error", "routing", "Model router failed; using the standard model")
                                    .scope(scope)
                                    .details(serde_json::json!({"routerModel": self.router_model, "error": e})),
                            );
                            (base, format!("router error: {e}"), true)
                        }
                    }
                }
            }
        };
        let routing = {
            let mut r = self.routing.lock().unwrap();
            r.model = model.clone();
            r.reason = reason;
            r.auto = auto;
            r.usage = usage;
            if resolved_deep.is_some() {
                r.deep_model = resolved_deep;
            }
            r.clone()
        };
        self.set_model(model);
        let requested = self.effort.lock().unwrap().0;
        let (resolution, changed) = self.apply_effort(requested);
        if changed {
            emit(self.effort_event(&resolution));
        }
        // session_run span 在 submit 时用基础模型创建；路由（含 deep / latest: / auto）确定后更新为实际模型和推理强度。
        let span = tracing::Span::current();
        if span.metadata().is_some_and(|m| m.name() == "session_run") {
            span.record("model", tracing::field::display(&routing.model));
            span.record("reasoning_effort", resolution.effective.map(|l| l.as_str()).unwrap_or("-"));
        }
        tracing::info!(session_id = %self.session_id, depth = routing.depth.as_str(), model = %routing.model, reason = %routing.reason, "model routed");
        emit(AgentEvent::ModelRouted { routing: serde_json::to_value(&routing).unwrap_or_default() });
    }
}

impl SessionHandle {
    /// 运行中则排队（默认 follow_up），否则后台启动一次 run。
    pub fn submit(self: &Arc<Self>, text: String, mode: Option<&str>) -> Disposition {
        self.submit_message(Message::user_text(text), mode).disposition
    }

    /// 同 [`Self::submit`]，提交一条现成的消息。
    pub fn submit_message(self: &Arc<Self>, msg: Message, mode: Option<&str>) -> Submission {
        let mut claims = self.claims.lock().unwrap();
        let (disposition, events) = self.enqueue(msg, mode);
        if disposition == Disposition::Started {
            claims.next_run();
        }
        claims.open += 1;
        Submission { disposition, events, run: claims.run }
    }

    /// 独占会话，见 [`Agent::try_exclusive`]；正在运行或已经离开内存时返回 None。期间排队的消息都属于 [`Self::resume`] 启动的 run。
    pub(crate) fn pause(&self) -> Option<agent_core::ExclusiveGuard> {
        let mut claims = self.claims.lock().unwrap();
        if claims.closed {
            return None;
        }
        let paused = self.agent.try_exclusive()?;
        claims.next_run();
        // 独占自己也算一份：排队的请求到了时限不能中止它
        claims.open = 1;
        Some(paused)
    }

    /// 结束独占，按顺序重新提交期间排队的消息。会话已经离开内存时丢弃它们，等着它们的请求得到“已中止”，与中止 run 一样。
    pub(crate) fn resume(self: &Arc<Self>, paused: agent_core::ExclusiveGuard) {
        // 一直持锁，中间不会插进别的提交；这些消息在排队时已经登记过
        let mut claims = self.claims.lock().unwrap();
        claims.open -= 1;
        let queued = paused.release();
        if claims.closed && !queued.is_empty() {
            tracing::warn!(issue = "typed", discarded = queued.len(), "discarded queued messages after abort");
            self.agent.emit(AgentEvent::AgentSettled { aborted: true });
            return;
        }
        for (message, mode) in queued {
            self.enqueue(message, Some(mode));
        }
    }

    /// 会话离开内存：中止 run，独占结束后也不再处理期间排队的消息。
    pub(crate) fn close(&self) {
        self.claims.lock().unwrap().closed = true;
        self.agent.abort();
    }

    /// 等 run 结束：它在写入最后的消息之后才算结束。
    pub(crate) async fn settled(&self) {
        while self.agent.is_running() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 启动或排队，不改动 [`RunClaims`]。
    fn enqueue(self: &Arc<Self>, msg: Message, mode: Option<&str>) -> (Disposition, tokio::sync::broadcast::Receiver<AgentEvent>) {
        self.dynamic.prompted.store(true, Ordering::Relaxed);
        self.run_generation.fetch_add(1, Ordering::Relaxed);
        if self.scope().task_id.is_none() {
            self.issues.subscribe(crate::issues::ScopeKey::Session(self.id.clone()), self.owner.clone(), self.issue_targets.clone());
        }
        if !self.observing.swap(true, Ordering::Relaxed) {
            let mut rx = self.subscribe();
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                loop {
                    let event = rx.recv().await;
                    let Some(h) = weak.upgrade() else { break };
                    match event {
                        Ok(event) => {
                            h.report_event(&event);
                            if matches!(event, AgentEvent::AgentSettled { .. }) {
                                let generation = h.run_generation.load(Ordering::Relaxed);
                                let weak = Arc::downgrade(&h);
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(250)).await;
                                    if let Some(h) = weak.upgrade() {
                                        if h.run_generation.load(Ordering::Relaxed) == generation && !h.agent.is_running() {
                                            h.issues.unsubscribe(&crate::issues::ScopeKey::Session(h.id.clone()));
                                        }
                                    }
                                });
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => h.report_lag(n),
                        Err(_) => break,
                    }
                }
            });
        }
        let mut activity = self.last_activity.lock().unwrap();
        *activity = Instant::now();
        let msg_len = match &msg {
            Message::User { content, .. } => content.iter().map(|c| if let agent_ai::Content::Text { text } = c { text.chars().count() } else { 0 }).sum(),
            _ => 0,
        };
        let this = self.clone();
        // 会话 span 挂在当前请求 span 之下，因此运行期间的日志同时带 request_id / bot / session_id / profile
        // model / reasoning_effort 每个 span 只记录一次：text 日志里 `span.record` 是追加而非覆盖，
        // 创建时就赋值、路由后再 record 会让同名字段出现两次。未路由时留空，由 route_first_run 记录实际值。
        let requested = self.requested_effort().map(|l| l.as_str()).unwrap_or("-");
        let span = tracing::info_span!("session_run", session_id = %self.id, bot = %self.owner, profile = %self.profile, provider = %self.agent.config.provider.id(), account = %self.account, model = tracing::field::Empty, requested_reasoning_effort = requested, reasoning_effort = tracing::field::Empty);
        if self.dynamic.routing.lock().unwrap().decided {
            span.record("model", tracing::field::display(self.agent.config.model.get()));
            span.record("reasoning_effort", self.agent.config.reasoning.get().map(|l| l.as_str()).unwrap_or("-"));
        }
        let _entered = span.enter();
        let started = std::time::Instant::now();
        let (disposition, events) = self.agent.submit_with(msg, mode, move |new| {
            let (mut input, mut output, mut reasoning_tokens, mut tools) = (0u64, 0u64, 0u64, 0usize);
            let mut stop = None;
            for m in &new {
                match m {
                    Message::Assistant(a) => {
                        input += a.usage.input;
                        output += a.usage.output;
                        reasoning_tokens += a.usage.reasoning;
                        if a.api.is_some() || this.agent.config.provider.id() == "anthropic" {
                            *this.dynamic.last_call.lock().unwrap() = Some((a.api, a.reasoning_effort));
                        }
                        stop = Some(a.stop_reason);
                        if let Some(e) = &a.error_message {
                            tracing::warn!(issue = "typed", error = %e, "assistant message ended with error");
                        }
                    }
                    Message::ToolResult(_) => tools += 1,
                    _ => {}
                }
            }
            tracing::info!(latency_ms = started.elapsed().as_millis() as u64, messages = new.len(), tool_calls = tools, input_tokens = input, output_tokens = output, reasoning_tokens, stop_reason = ?stop, "run finished");
            // 消息已由 ContextHooks::on_message 逐条写入 JSONL；这里只同步可变元数据（模型/推理强度/路由）
            this.hooks.sync_meta();
            // 持久化完成后更新：长时间运行不会消耗下一次空闲窗口。
            *this.last_activity.lock().unwrap() = Instant::now();
        });
        drop(activity);
        tracing::info!(prompt_chars = msg_len, ?disposition, "message submitted");
        (disposition, events)
    }

    /// `run` 里的一次提交到了时限，而且已经没有人在等它。其它提交也都如此时中止 run；返回是否中止。
    pub fn abandon_run(&self, run: u64) -> bool {
        // 提交时也持有这把锁：不会中止恰好在这时加入的消息
        let mut claims = self.claims.lock().unwrap();
        if claims.run != run {
            return false;
        }
        claims.open -= 1;
        if claims.open > 0 {
            return false;
        }
        self.agent.abort();
        true
    }

    /// 实际生效的推理强度：上次修改之后有调用记录时取最近一次真正发送的值（含运行时降级），否则取会话解析后的值。
    pub fn effective_effort(&self) -> Option<ThinkingLevel> {
        match *self.dynamic.last_call.lock().unwrap() {
            Some((_, e)) => e,
            None => self.agent.config.reasoning.get(),
        }
    }

    /// 最近一次调用实际使用的 API（还没调用过时为 None）。
    pub fn effective_api(&self) -> Option<agent_ai::Api> {
        self.dynamic.last_call.lock().unwrap().and_then(|(a, _)| a)
    }

    /// 调用方/配置请求的推理强度（解析前）。
    pub fn requested_effort(&self) -> Option<ThinkingLevel> {
        self.dynamic.effort.lock().unwrap().0
    }

    /// 当前模型
    pub fn model(&self) -> String {
        self.agent.config.model.get()
    }

    pub fn provider_id(&self) -> &str {
        &self.dynamic.provider_id
    }

    /// 修改会话推理强度（粘性，从下一次模型调用生效，运行中也一样）；按当前模型的 top-3 规则解析。
    pub fn set_reasoning_effort(&self, requested: Option<ThinkingLevel>) -> EffortChange {
        let (resolution, _) = self.dynamic.apply_effort(requested);
        self.agent.emit(self.dynamic.effort_event(&resolution));
        self.hooks.sync_meta();
        EffortChange { requested: resolution.requested, effective: resolution.effective, adjusted: resolution.adjusted, allowed: self.dynamic.allowed_efforts() }
    }

    /// 只能在第一次 prompt 之前修改 depth。
    pub fn set_depth(&self, depth: Depth) -> Result<()> {
        if self.dynamic.prompted.load(Ordering::Relaxed) {
            bail!(DepthLocked);
        }
        self.dynamic.routing.lock().unwrap().depth = depth;
        self.dynamic.plan();
        let requested = self.requested_effort();
        let (resolution, changed) = self.dynamic.apply_effort(requested);
        if changed {
            self.agent.emit(self.dynamic.effort_event(&resolution));
        }
        self.hooks.sync_meta();
        Ok(())
    }

    pub fn routing(&self) -> Routing {
        self.dynamic.routing.lock().unwrap().clone()
    }

    /// reasoningEffort（实际值）/ requestedReasoningEffort / effortAdjusted / allowedEfforts / routing
    pub fn effort_fields(&self) -> serde_json::Map<String, serde_json::Value> {
        let (requested, adjusted) = self.dynamic.effort.lock().unwrap().clone();
        let value = serde_json::json!({
            "reasoningEffort": self.effective_effort(),
            "requestedReasoningEffort": requested,
            "effortAdjusted": adjusted,
            "allowedEfforts": self.dynamic.allowed_efforts(),
            "routing": self.routing(),
        });
        match value {
            serde_json::Value::Object(map) => map,
            _ => unreachable!(),
        }
    }

    pub fn set_request_id(&self, request_id: String) {
        self.dynamic.issue_scope.lock().unwrap().request_id = Some(request_id);
    }

    pub fn scope(&self) -> IssueScope {
        self.dynamic.issue_scope.lock().unwrap().clone()
    }

    pub fn report_issue(&self, severity: Severity, kind: &str, component: &str, message: &str, details: serde_json::Value) {
        self.issues.report(IssueEvent::new(severity, kind, component, message).scope(self.scope()).details(details));
    }

    pub fn report_lag(&self, skipped: u64) {
        self.report_issue(Severity::Warn, "events_lagged", "session", "Subscriber dropped events", serde_json::json!({"skipped": skipped}));
    }

    fn report_event(&self, event: &AgentEvent) {
        match event {
            AgentEvent::MessageRetry { attempt, reason, max_retries, delay_ms, kind, discarded_tool_calls } => match crate::accounts::parse_failover(reason) {
                Some((from, to, class)) => {
                    self.dynamic.issue_scope.lock().unwrap().account = Some(to.to_string());
                    let message = format!("Switched account {from} -> {to} ({class})");
                    self.report_issue(Severity::Warn, "account_failover", "llm", &message, serde_json::json!({"from": from, "to": to, "reason": class, "attempt": attempt}));
                }
                None => self.report_issue(
                    Severity::Warn,
                    "llm_retry",
                    "llm",
                    "Retrying LLM call; partial message discarded",
                    serde_json::json!({"attempt": attempt, "maxRetries": max_retries, "kind": kind, "delayMs": delay_ms, "discardedToolCalls": discarded_tool_calls}),
                ),
            },
            AgentEvent::MessageEnd { message: Message::Assistant(a) }
                if a.stop_reason == agent_ai::StopReason::Error || (a.error_message.is_some() && a.stop_reason != agent_ai::StopReason::Aborted) =>
            {
                if let Some(account) = &a.account {
                    self.dynamic.issue_scope.lock().unwrap().account = Some(account.clone());
                }
                let error = a.error_message.as_deref().unwrap_or("");
                let (kind, status) = classify_llm_error(error);
                let summary = llm_error_summary(error, &self.issues);
                self.report_issue(Severity::Error, kind, "llm", &summary, serde_json::json!({"status": status, "stopReason": a.stop_reason}));
            }
            AgentEvent::ToolExecutionEnd { tool_name, tool_call_id, result, is_error: true } => {
                let text = result.content.iter().filter_map(|c| if let agent_ai::Content::Text { text } = c { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join(" ").to_lowercase();
                let kind = if text.contains("timed out") {
                    "tool_timeout"
                } else if text.contains("[aborted]") || text.contains("aborted before execution") {
                    "tool_aborted"
                } else if self.caller_tools.contains(tool_name) {
                    "callback_failed"
                } else {
                    "tool_error"
                };
                let exit_code = text.split("exit code ").nth(1).and_then(|s| s.split(|c: char| !c.is_ascii_digit() && c != '-').next()).and_then(|s| s.parse::<i32>().ok());
                self.issues.report(
                    IssueEvent::new(Severity::Warn, kind, "tool", "Tool execution failed")
                        .scope(self.scope())
                        .tool(tool_name)
                        .details(serde_json::json!({"toolCallId": tool_call_id, "exitCode": exit_code})),
                );
            }
            AgentEvent::MessageEnd { message: Message::Assistant(a) } => {
                if let Some(account) = &a.account {
                    self.dynamic.issue_scope.lock().unwrap().account = Some(account.clone());
                }
            }
            AgentEvent::ApprovalResolved { decision: agent_core::ApprovalDecision::Timeout, tool, call_id, approved, .. } => {
                self.issues.report(
                    IssueEvent::new(Severity::Warn, "approval_timeout", "tool", "Tool approval timed out")
                        .scope(self.scope())
                        .tool(tool)
                        .details(serde_json::json!({"toolCallId": call_id, "approved": approved})),
                );
            }
            AgentEvent::RunOutcome { kind } => self.report_issue(if kind == "task_panic" { Severity::Fatal } else { Severity::Warn }, kind, "runtime", kind, serde_json::json!({})),
            AgentEvent::AgentSettled { aborted: true } => self.report_issue(Severity::Warn, "run_aborted", "runtime", "Run aborted", serde_json::json!({})),
            _ => {}
        }
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<AgentEvent> {
        self.agent.subscribe()
    }
}

/// 调用方在创建会话时可以提交的覆盖项（都受 profile 权限约束）。未知字段 ⇒ 反序列化失败（HTTP 400），避免拼写错误被静默忽略。
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRequest {
    pub provider: Option<String>,
    pub profile: Option<String>,
    /// 会话工作目录：绝对路径或相对第一个可用的 workspaceRoots；受 profile.allowedWorkspaceRoots 约束。
    pub cwd: Option<PathBuf>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    /// 覆盖 profile 的默认模型；受 profile.allowedModels 限制
    pub model: Option<String>,
    /// 推理强度 none|minimal|low|medium|high|xhigh|max 或 provider 的小写名称；按模型 top-3 规则解析（钳制时记 warn）
    pub reasoning_effort: Option<ThinkingLevel>,
    /// standard | deep | auto（显式 model 时忽略）；默认 profile.autoRoute ? auto : standard
    pub depth: Option<Depth>,
    /// OpenAI API：auto | chat | responses（覆盖 profile.api）
    pub api: Option<agent_ai::Api>,
    /// 会话账号；受 profile.allowedAccounts 限制（越权 ⇒ [`AccountNotAllowed`]，HTTP 403）
    pub account: Option<String>,
    /// 只能从 profile 已启用的工具里再收窄
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub caller_tools: Vec<CallerToolSpec>,
    /// 会话级工具审批策略（形状同 profile.toolApproval）；与 profile 策略取最严格的判定，因此只能收紧
    pub tool_approval: Option<agent_tools::ToolApproval>,
    /// 覆盖 profile.maxTurns（>= 1，没有封顶）；运行期可用 `POST /v1/sessions/{id}/turns` 调整
    pub max_turns: Option<u64>,
    /// 覆盖 profile.onMaxTurns：stop | ask | summarize
    pub on_max_turns: Option<agent_core::OnMaxTurns>,
    /// 覆盖 profile.maxTurnsAskTimeoutSecs（>= 1）
    pub max_turns_ask_timeout_secs: Option<u64>,
    /// 覆盖流空闲超时（秒，1..=7200）：请求 > profile > 账号 > provider > 全局；随会话持久化
    pub stream_idle_timeout_secs: Option<u64>,
    /// 覆盖 profile / 全局 llmMaxRetries（0..=20）；随会话持久化
    pub llm_max_retries: Option<u32>,
}

impl SessionRequest {
    fn validate_limits(&self) -> Result<()> {
        anyhow::ensure!(self.max_turns.is_none_or(|n| n >= 1), "maxTurns must be >= 1");
        anyhow::ensure!(self.max_turns_ask_timeout_secs.is_none_or(|n| n >= 1), "maxTurnsAskTimeoutSecs must be >= 1");
        if let Some(secs) = self.stream_idle_timeout_secs {
            crate::config::check_stream_idle_timeout("streamIdleTimeoutSecs", secs)?;
        }
        anyhow::ensure!(self.llm_max_retries.is_none_or(|n| n <= agent_ai::MAX_LLM_MAX_RETRIES), "llmMaxRetries must be between 0 and {}", agent_ai::MAX_LLM_MAX_RETRIES);
        Ok(())
    }
}

struct SessionTarget {
    model: String,
    explicit: bool,
    key: AccountKey,
}

/// 第一次 prompt 之后不能再修改 depth（路由不会重新进行）。
#[derive(Debug)]
pub struct DepthLocked;

impl std::fmt::Display for DepthLocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("depth can only be set before the first prompt (model routing is decided once per session)")
    }
}

impl std::error::Error for DepthLocked {}

/// 请求的账号不在 profile 的 allowedAccounts 里（包括未知账号：不区分“不存在”和“不允许”）。
#[derive(Debug)]
pub struct AccountNotAllowed {
    pub account: String,
    pub profile: String,
}

impl std::fmt::Display for AccountNotAllowed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "account '{}' is not allowed in profile '{}' (allowedAccounts)", self.account, self.profile)
    }
}

impl std::error::Error for AccountNotAllowed {}

#[derive(Debug)]
pub struct TooManySessions;

impl std::fmt::Display for TooManySessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("too many sessions for this client; delete a session or wait for idle expiry")
    }
}

impl std::error::Error for TooManySessions {}

/// [`Hub::prepare_session`] 的结果。
pub(crate) enum Prepared {
    /// 并发恢复：同一会话已经在内存里
    Existing(Arc<SessionHandle>),
    New(NewSession),
}

/// 已构造、尚未登记的会话。没有登记就被丢弃时（调用方超时、达到上限、关机）删除刚创建的 JSONL，不留孤儿文件。
pub(crate) struct NewSession {
    handle: Arc<SessionHandle>,
    /// 本次新建的会话文件；恢复的会话为 None，它的文件不能删
    fresh_file: Option<PathBuf>,
}

impl Drop for NewSession {
    fn drop(&mut self) {
        let Some(path) = self.fresh_file.take() else { return };
        tracing::info!(session_id = %self.handle.id, "session discarded before registration");
        if let Err(error) = agent_core::blocking::in_place(|| std::fs::remove_file(path)) {
            tracing::warn!(session_id = %self.handle.id, %error, "file of a discarded session could not be deleted");
        }
    }
}

/// 从 JSONL 重建会话所需的状态（见 sessions.rs `Hub::load_persisted`）。
pub(crate) struct Restore {
    pub store: Session,
    /// 活动上下文（已考虑压缩、已修复中断的工具调用）
    pub history: Vec<Message>,
    /// 原会话已确定的路由
    pub routing: Option<Routing>,
    /// 原会话收到过 prompt（depth 不能再改）
    pub prompted: bool,
    /// 活动上下文来自压缩（其中的用量统计已失效）
    pub compacted: bool,
    /// 创建时间（Unix 毫秒）
    pub created_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Timeout,
    Aborted,
}

/// Why [`Hub::submit_task`] did not accept a task.
#[derive(Debug)]
pub enum TaskRejected {
    /// Unknown session or shutdown
    NoSession,
    /// The journal did not respond in time
    Unresponsive(agent_core::blocking::BlockingError),
    /// Writing the journal failed
    NotSaved,
}

pub fn classify_llm_error(message: &str) -> (&'static str, Option<u16>) {
    let text = message.to_lowercase();
    let status = text.split("http ").skip(1).find_map(|suffix| {
        let digits = suffix.as_bytes();
        (digits.len() >= 3 && digits[..3].iter().all(u8::is_ascii_digit) && !digits.get(3).is_some_and(u8::is_ascii_digit)).then(|| suffix[..3].parse::<u16>().ok()).flatten()
    });
    let kind = if matches!(status, Some(401 | 403)) || text.contains("invalid api key") || text.contains("authentication_error") || text.contains("permission_error") {
        "llm_auth"
    } else if status == Some(429) || text.contains("rate_limit_error") || text.contains("rate_limit_exceeded") || text.contains("slow_down") {
        "llm_rate_limit"
    } else if text.contains("context length") || text.contains("context_length") || text.contains("prompt is too long") {
        "llm_context_overflow"
    } else if text.contains("idle timeout") || text.contains("idle timed out") {
        "llm_stream_timeout"
    } else {
        "llm_error"
    };
    (kind, status)
}

// Prefer the provider's message over its full JSON body (request IDs, metadata, etc.).
pub(crate) fn llm_error_summary(message: &str, reporter: &Reporter) -> String {
    let body = message.find('{').and_then(|start| serde_json::from_str::<serde_json::Value>(&message[start..]).ok());
    let summary = body
        .as_ref()
        .and_then(|body| body.pointer("/error/message").or_else(|| body.get("message")))
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .unwrap_or(message)
        .trim();
    let summary = if summary.is_empty() { "LLM request failed" } else { summary };
    // Redact before truncation: cutting a configured secret first could expose a prefix.
    reporter.redact(summary).chars().take(300).collect()
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct TargetDelivery {
    pub host: String,
    #[serde(flatten)]
    pub status: DeliveryStatus,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub task_id: String,
    pub owner: String,
    pub session_id: String,
    pub status: TaskStatus,
    pub created_at: u64,
    pub finished_at: Option<u64>,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
    pub delivery: Option<DeliveryStatus>,
    pub deliveries: Vec<TargetDelivery>,
    #[serde(skip)]
    finished: Option<Instant>,
}

impl Task {
    /// A record that the next start drops: without it, that start would report a task that was never accepted
    /// as interrupted.
    pub(crate) fn expired(self) -> Self {
        Self { status: TaskStatus::Failed, finished_at: Some(0), ..self }
    }
}

pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[derive(Clone)]
pub struct WebhookQueue {
    store: std::sync::Weak<crate::store::Store>,
    reporter: Arc<Reporter>,
    target: WebhookTarget,
    client: String,
    session_id: String,
    task_id: String,
    index: usize,
    policy: RetryPolicy,
}

impl WebhookQueue {
    pub fn send(&self, (event, payload): (&'static str, serde_json::Value)) -> Result<()> {
        let store = self.store.upgrade().ok_or_else(|| anyhow::anyhow!("hub stopped"))?;
        let delivery = crate::store::Delivery {
            url: self.target.url.clone(),
            payload,
            client: Some(self.client.clone()),
            session_id: Some(self.session_id.clone()),
            task_id: Some(self.task_id.clone()),
            index: Some(self.index),
            status: DeliveryStatus { delivery_id: uuid::Uuid::new_v4().to_string(), event: event.into(), state: DeliveryState::Pending, attempts: 0, last_status: None, last_error: None },
        };
        store.save_delivery(&delivery)?;
        store.start(delivery, Some(self.target.clone()), &self.reporter, self.policy.clone());
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum StoreMode {
    Memory,
    Persistent,
}

pub struct Hub {
    pub config: Config,
    pub issues: Arc<Reporter>,
    /// 已加载的 provider 实例，按 (provider, account)
    pub(crate) providers: BTreeMap<AccountKey, Arc<dyn Provider>>,
    /// 配置了但启动时加载失败的账号 → 失败原因（只进日志，不进 HTTP 响应）
    unavailable: BTreeMap<AccountKey, String>,
    /// 账号冷却表（failover）
    cooldowns: Arc<Cooldowns>,
    default_provider: String,
    registry: ToolRegistry,
    /// MCP 服务器（profile 的 `mcpServers`）；serve / run / rpc 启动时由 main 调用 `start`
    pub(crate) mcp: Arc<crate::mcp::McpManager>,
    /// 会话 JSONL 根目录（每个 client 一个子目录）；None = 不持久化
    pub(crate) session_dir: Option<PathBuf>,
    pub(crate) sessions: Mutex<HashMap<String, Arc<SessionHandle>>>,
    pub(crate) store: Arc<crate::store::Store>,
    /// 用量日志（`<dataDir>/usage`），不占用 state/ 的独占锁
    pub(crate) usage: Arc<crate::usage::Journal>,
    /// Immutable pricing snapshots; construction does not touch disk or network.
    pub(crate) pricing: Arc<crate::usage::price_store::PriceStore>,
    shutting_down: AtomicBool,
    http: reqwest::Client,
    /// 请求路径上单次文件系统操作的时限
    pub(crate) fs_timeout: Duration,
    #[cfg(test)]
    pub(crate) callback_timeout: Option<Duration>,
    models_cache: Arc<ModelsCache>,
}

fn expand_tools(names: &[String]) -> Result<Vec<String>> {
    let mut out = vec![];
    for n in names {
        match n.strip_prefix("preset:") {
            Some(p) => out.extend(preset(p).ok_or_else(|| anyhow::anyhow!("unknown preset '{p}'"))?),
            None => out.push(n.clone()),
        }
    }
    out.dedup();
    Ok(out)
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ProviderModel {
    pub provider: String,
    pub account: String,
    #[serde(flatten)]
    pub model: ModelInfo,
}

#[derive(Default, Clone, Copy)]
pub struct KeyFiles<'a> {
    pub openai: Option<&'a std::path::Path>,
    pub anthropic: Option<&'a std::path::Path>,
}

pub fn select_provider<'a>(requested: Option<&'a str>, profile: Option<&'a str>, model: &str, default: &'a str) -> &'a str {
    requested.or(profile).unwrap_or_else(|| if model.starts_with("claude-") { "anthropic" } else { default })
}

/// key 配置错误：provider 未配置 / key 未找到 / 必需账号未声明。文案只含 provider、账号、环境变量名与配置路径，
/// 不含 key 材料，因此可以原样进入 `serve` 的启动错误与 startup_failed issue（见 main.rs `startup_failure`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyConfigError(pub String);

impl std::fmt::Display for KeyConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KeyConfigError {}

fn not_configured(id: &str) -> KeyConfigError {
    let upper = id.to_ascii_uppercase();
    KeyConfigError(format!(
        "provider {id} is not configured (set --{id}-key-file / {upper}_API_KEY_FILE / providers.{id}.apiKeyFile / apiKeyKeychain / {upper}_API_KEY, or run `sub-bot keys set --provider {id}`)"
    ))
}

/// 一个账号的 key 来源声明（hub / probe / `keys check` 共用）：CLI 文件（仅 default）、账号块声明的来源、受管存储。
/// `account` 是 [`Config::provider_accounts`] 折叠后的账号块（default 已含旧字段）。
pub(crate) fn account_key_spec<'a>(pk: &'a ProviderKey, name: &'a str, account: &'a AccountConfig, files: KeyFiles<'a>, managed: &ManagedStore) -> AccountKeySpec<'a> {
    let id = pk.provider;
    let mut spec = AccountKeySpec::new(pk, name, managed.clone());
    if name == DEFAULT_ACCOUNT {
        spec.cli_file = if id == "openai" { files.openai } else { files.anthropic };
    }
    spec.config_file = account.api_key_file.as_deref();
    spec.keychain = account.api_key_keychain.as_ref().map(|k| k.resolve(id, name));
    spec.account_env = account.api_key_env.as_deref();
    spec
}

/// 账号实际使用的 baseUrl：`<P>_BASE_URL`（仅 default 账号）> 账号 baseUrl > provider baseUrl。
pub(crate) fn account_base_url(config: &Config, id: &str, name: &str, account: &AccountConfig, getenv: impl Fn(&str) -> Option<String>) -> Option<String> {
    let env = if name == DEFAULT_ACCOUNT { getenv(&format!("{}_BASE_URL", id.to_ascii_uppercase())).filter(|s| !s.trim().is_empty()) } else { None };
    env.or_else(|| account.base_url.clone()).or_else(|| config.providers.get(id).and_then(|p| p.base_url.clone()))
}

/// 按账号构造 provider 实例（openai：账号级 baseUrl + organization/project 请求头）。
pub(crate) fn build_provider(config: &Config, id: &str, name: &str, account: &AccountConfig, key: agent_ai::Secret, getenv: impl Fn(&str) -> Option<String>) -> Arc<dyn Provider> {
    let base_url = account_base_url(config, id, name, account, getenv);
    // 实例默认：账号 > provider > 全局；profile / 会话级覆盖通过 Request.stream_idle_timeout 传入
    let timeout = Duration::from_secs(config.account_stream_idle_timeout_secs(id, account));
    match id {
        "openai" => {
            Arc::new(OpenAiProvider::with_options(key, OpenAiOptions { base_url, organization: account.organization.clone(), project: account.project.clone(), stream_idle_timeout: Some(timeout) }))
        }
        "anthropic" => Arc::new(AnthropicProvider::with_stream_idle_timeout(key, base_url, timeout)),
        _ => unreachable!("known provider key"),
    }
}

/// 保留可安全展示的类型：`KeychainError`（只含 service/account）与 `NotFound` → [`KeyConfigError`]（只含来源描述）。
/// `Source` 可能回显路径/读取细节，转成纯文本（启动失败时只显示通用文案）。
pub(crate) fn key_load_error(e: KeyLoadError) -> anyhow::Error {
    match e {
        KeyLoadError::Keychain(k) => anyhow::Error::new(k),
        KeyLoadError::NotFound(m) => anyhow::Error::new(KeyConfigError(m)),
        e => anyhow::Error::msg(e.to_string()),
    }
}

/// 启动时必须加载成功的账号（其它账号可选）：
/// - 默认 provider 与全局默认模型推断出的 provider 的默认账号；
/// - 每个 profile 解析出的 provider 下 profile 自己的账号（显式 `account`，缺省为该 provider 的 defaultAccount）。
///
/// 只经由 profile（且 profile 指定了命名账号）使用的 provider，其默认账号不是必需的。
pub(crate) fn required_accounts(config: &Config, default: &str) -> BTreeSet<AccountKey> {
    let mut required: BTreeSet<AccountKey> = [default, select_provider(None, None, &config.default_model, default)].into_iter().map(|id| AccountKey::new(id, config.default_account_of(id))).collect();
    for p in config.profiles.values() {
        let id = select_provider(None, p.provider.as_deref(), p.model.as_deref().unwrap_or(&config.default_model), default);
        required.insert(AccountKey::new(id, p.account.as_deref().unwrap_or_else(|| config.default_account_of(id))));
    }
    required.retain(|k| k.provider != "faux");
    required
}

/// 限时的 Keychain 读取器（启动加载用）：每次读取在独立线程上进行，最多等 `keychainTimeoutSecs`；
/// 超过 `grace` 仍未返回 ⇒ 记一次 WARN + `keychain_waiting` issue（提示去 Mac 屏幕上找授权对话框）。
/// 超时 ⇒ `KeychainError::Timeout`，与其它 Keychain 错误同样处理（必需账号 ⇒ 启动失败；可选账号 ⇒ unavailable）。
pub(crate) fn timed_keychain(inner: Arc<dyn KeychainReader>, timeout_secs: u64, grace: Duration, issues: Arc<Reporter>) -> TimedKeychain {
    TimedKeychain::new(inner, Duration::from_secs(timeout_secs)).grace(grace).on_wait(move |service, account| {
        let hint = agent_ai::keychain::wait_hint(service, account);
        tracing::warn!(issue = "typed", service, account, "{hint}");
        issues.report(IssueEvent::new(Severity::Warn, "keychain_waiting", "config", hint).details(serde_json::json!({"service": service, "account": account})));
    })
}

/// 加载结果：成功的 provider 实例 + 失败的可选账号。
pub(crate) struct LoadedProviders {
    pub providers: BTreeMap<AccountKey, Arc<dyn Provider>>,
    pub unavailable: BTreeMap<AccountKey, String>,
}

fn load_providers(
    config: &Config,
    default: &str,
    files: KeyFiles<'_>,
    issues: &Reporter,
    getenv: impl Fn(&str) -> Option<String>,
    keychain: &dyn KeychainReader,
    managed: &ManagedStore,
) -> Result<LoadedProviders> {
    crate::config::validate_provider(default)?;
    let required = required_accounts(config, default);
    // 例如 CLI --provider 改变了 profile 解析出的 provider，而 profile.account 只在原 provider 下定义
    if let Some(missing) = required.iter().find(|k| !config.provider_accounts(&k.provider).contains_key(&k.account)) {
        return Err(KeyConfigError(format!("account '{}' is not configured for provider {}", missing.account, missing.provider)).into());
    }
    let mut providers: BTreeMap<AccountKey, Arc<dyn Provider>> = BTreeMap::new();
    let mut unavailable = BTreeMap::new();
    providers.insert(AccountKey::from("faux"), Arc::new(FauxProvider));
    for pk in agent_ai::secrets::PROVIDER_KEYS {
        let id = pk.provider;
        // 启动时一次性加载所有配置的账号（不懒加载）
        for (name, account) in config.provider_accounts(id) {
            let key_id = AccountKey::new(id, &name);
            let is_required = required.contains(&key_id);
            let spec = account_key_spec(pk, &name, &account, files, managed);
            // 不为判定“是否配置”去探测受管存储/Keychain：default 账号只有 required 或声明了来源时才加载
            if name == DEFAULT_ACCOUNT && !is_required && !spec.has_explicit_source(&getenv) {
                tracing::debug!(provider = id, account = %name, "account not configured; skipping");
                continue;
            }
            match load_account_key(&spec, &getenv, keychain) {
                Ok((key, source)) => {
                    issues.add_secret(key.expose().to_owned());
                    tracing::info!(provider = id, account = %name, key_source = %source, "api key loaded");
                    providers.insert(key_id, build_provider(config, id, &name, &account, key, &getenv));
                }
                Err(KeyLoadError::NotFound(_)) if is_required && name == DEFAULT_ACCOUNT => return Err(not_configured(id).into()),
                Err(e) if is_required => return Err(key_load_error(e)),
                Err(e) => {
                    let reason = match &e {
                        KeyLoadError::NotFound(_) => "not_found",
                        KeyLoadError::Source(_) => "source_error",
                        KeyLoadError::Keychain(_) => "keychain",
                    };
                    tracing::warn!(issue = "typed", provider = id, account = %name, error = %e, "account unavailable");
                    issues.report(
                        IssueEvent::new(Severity::Warn, "account_unavailable", "config", format!("Account {} could not be loaded; requests selecting it will fail", key_id.label()))
                            .scope(IssueScope { provider: Some(id.into()), account: Some(name.clone()), ..Default::default() })
                            .details(serde_json::json!({"provider": id, "account": name, "reason": reason})),
                    );
                    unavailable.insert(key_id, e.to_string());
                }
            }
        }
    }
    Ok(LoadedProviders { providers, unavailable })
}

impl Hub {
    /// In-memory journals for standalone commands; session history remains independently configurable.
    /// `openai_key_file`：命令行 `--openai-key-file`。key 的加载顺序见 `agent_ai::secrets::load_account_key`。
    pub fn new(config: Config, provider_name: &str, session_dir: Option<PathBuf>, openai_key_file: Option<&std::path::Path>) -> Result<Arc<Self>> {
        Self::with_reporter(config, provider_name, session_dir, openai_key_file, crate::issues::global().unwrap_or_else(Reporter::noop), StoreMode::Memory)
    }

    pub fn with_reporter(
        config: Config,
        provider_name: &str,
        session_dir: Option<PathBuf>,
        openai_key_file: Option<&std::path::Path>,
        issues: Arc<Reporter>,
        store_mode: StoreMode,
    ) -> Result<Arc<Self>> {
        Self::with_provider_keys(config, provider_name, session_dir, KeyFiles { openai: openai_key_file, anthropic: None }, issues, store_mode)
    }

    pub fn with_provider_keys(config: Config, provider_name: &str, session_dir: Option<PathBuf>, files: KeyFiles<'_>, issues: Arc<Reporter>, store_mode: StoreMode) -> Result<Arc<Self>> {
        config.validate()?;
        if let Some(dir) = &session_dir {
            // 临时回退 dataDir 下的会话目录同样要求属主/权限安全
            crate::config::prepare_temp_data_dir(dir, true)?;
            tracing::info!(dir = %dir.display(), "session persistence enabled");
        }
        let keychain = timed_keychain(Arc::new(SystemKeychain), config.keychain_timeout_secs, agent_ai::keychain::WAIT_HINT_GRACE, issues.clone());
        let LoadedProviders { providers, unavailable } = load_providers(&config, provider_name, files, &issues, |k| std::env::var(k).ok(), &keychain, &ManagedStore::system())?;
        let registry = ToolRegistry::with_builtins();
        let mcp = Arc::new(crate::mcp::McpManager::new(&config, issues.clone())?);
        let store = match store_mode {
            StoreMode::Memory => crate::store::Store::memory(),
            StoreMode::Persistent => crate::store::Store::open(&config.data_dir().join("state"), Duration::from_secs(config.task_ttl_secs))?,
        };
        let data_dir = config.data_dir();
        let fs_timeout = Duration::from_secs(config.fs_timeout_secs);
        let keepalive_timeout = Duration::from_secs(config.tcp_keepalive_timeout_secs);
        let usage = Arc::new(crate::usage::Journal::for_data_dir_with_timeout(&data_dir, fs_timeout));
        let pricing = Arc::new(crate::usage::price_store::PriceStore::new(data_dir, &config.effective_pricing()));
        let pending = store.pending();
        issues.attach_store(&store);
        let interrupted: Vec<String> = store.tasks.lock().unwrap().values().filter(|t| matches!(t.status, TaskStatus::Queued | TaskStatus::Running)).map(|t| t.task_id.clone()).collect();
        for id in interrupted {
            let updated = store.update_task(&id, |task| {
                task.status = TaskStatus::Failed;
                task.error = Some("interrupted by restart".into());
                task.finished_at = Some(unix_ms());
            });
            let Some((task, saved)) = updated else { continue };
            saved?;
            let scope = IssueScope { client: Some(task.owner.clone()), task_id: Some(id.clone()), session_id: Some(task.session_id.clone()), ..Default::default() };
            if let Some(client) = config.clients.iter().find(|c| c.name == task.owner) {
                issues.subscribe(crate::issues::ScopeKey::Task(id.clone()), task.owner.clone(), client.resolved_webhooks.clone());
            }
            issues.report(IssueEvent::new(Severity::Error, "task_interrupted", "store", "interrupted by restart").scope(scope));
            issues.unsubscribe(&crate::issues::ScopeKey::Task(id));
        }
        for delivery in pending {
            let targets = match &delivery.client {
                Some(client) => config.clients.iter().find(|c| &c.name == client).map(|c| c.resolved_webhooks.as_slice()).unwrap_or(&[]),
                None => config.alerts.resolved.as_slice(),
            };
            let route = delivery.task_id.as_ref().map(|id| crate::issues::ScopeKey::Task(id.clone()));
            if let (Some(key), Some(client)) = (&route, &delivery.client) {
                issues.subscribe(key.clone(), client.clone(), targets.to_vec());
            }
            let target = targets.iter().chain(config.alerts.resolved.iter()).find(|t| t.target.url == delivery.url).map(|t| t.target.clone());
            store.start(delivery, target, &issues, RetryPolicy { max_attempts: config.webhook_max_attempts, ..Default::default() });
            if let Some(key) = route {
                issues.unsubscribe(&key);
            }
        }
        Ok(Arc::new(Self {
            issues,
            store,
            usage,
            pricing,
            config,
            providers,
            unavailable,
            cooldowns: Default::default(),
            default_provider: provider_name.into(),
            registry,
            mcp,
            session_dir,
            sessions: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            http: agent_ai::http::client_builder_with_keepalive(keepalive_timeout).build().expect("HTTP client setup failed"),
            fs_timeout,
            #[cfg(test)]
            callback_timeout: None,
            models_cache: Default::default(),
        }))
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Relaxed)
    }

    /// The task is durable before it is accepted. The journal write (fsync) happens without the session lock;
    /// admission and registration then share that lock with shutdown/removal.
    pub fn submit_task(&self, client: &Client, session_id: &str, text: String, targets: &[ResolvedTarget]) -> Result<(Task, tokio::sync::broadcast::Receiver<AgentEvent>), TaskRejected> {
        if self.is_shutting_down() || self.get(client, session_id).is_none() {
            return Err(TaskRejected::NoSession);
        }
        let task = Task {
            task_id: uuid::Uuid::new_v4().to_string(),
            owner: client.name.clone(),
            session_id: session_id.into(),
            status: TaskStatus::Running,
            created_at: unix_ms(),
            finished_at: None,
            result: None,
            error: None,
            delivery: None,
            deliveries: vec![],
            finished: None,
        };
        if self.store.save_new_task(&task, self.fs_timeout).map_err(TaskRejected::Unresponsive)?.is_err() {
            self.report_unsaved_task();
            return Err(TaskRejected::NotSaved);
        }
        let sessions = self.sessions.lock().unwrap();
        let Some(h) = sessions.get(session_id).filter(|h| h.owner == client.name && !self.is_shutting_down()) else {
            drop(sessions);
            // The session went away during the write.
            let _ = self.store.discard_task(task);
            return Err(TaskRejected::NoSession);
        };
        h.dynamic.issue_scope.lock().unwrap().task_id = Some(task.task_id.clone());
        self.store.tasks.lock().unwrap().insert(task.task_id.clone(), task.clone());
        let issue_targets: Vec<_> = targets.iter().filter(|t| t.wants("issues")).cloned().collect();
        if !issue_targets.is_empty() {
            // I1 routes each matching scope independently; task events already carry task_id.
            self.issues.subscribe(crate::issues::ScopeKey::Task(task.task_id.clone()), client.name.clone(), issue_targets);
        }
        Ok((task, h.submit_message(Message::user_text(text), None).events))
    }

    pub fn unsubscribe_task(&self, task_id: &str, session: &SessionHandle) {
        self.issues.unsubscribe(&crate::issues::ScopeKey::Task(task_id.into()));
        let mut scope = session.dynamic.issue_scope.lock().unwrap();
        // A newer task may already have replaced the scope during the grace period.
        if scope.task_id.as_deref() == Some(task_id) {
            scope.task_id = None;
        }
    }

    pub fn get_task(&self, client: &Client, id: &str) -> Option<Task> {
        self.store.tasks.lock().unwrap().get(id).filter(|t| t.owner == client.name).cloned()
    }

    pub fn finish_task(&self, id: &str, status: TaskStatus, result: serde_json::Value) -> Option<Task> {
        self.update_task(id, |task| {
            task.status = status;
            task.error = result["error"].as_str().map(str::to_owned);
            task.result = Some(result);
            task.finished_at = Some(unix_ms());
            task.finished = Some(Instant::now());
        })
    }

    fn update_task(&self, id: &str, change: impl FnOnce(&mut Task)) -> Option<Task> {
        let (task, saved) = self.store.update_task(id, change)?;
        if saved.is_err() {
            self.report_unsaved_task();
        }
        Some(task)
    }

    fn report_unsaved_task(&self) {
        self.issues.report(IssueEvent::new(Severity::Error, "store_write_failed", "store", "Task journal write failed"));
    }

    /// Enqueue durably before spawning network work. Workers never retain the hub.
    pub fn webhook_queue(self: &Arc<Self>, id: String, target: WebhookTarget) -> WebhookQueue {
        let delivery = TargetDelivery {
            host: crate::issues::host(&target.url),
            status: DeliveryStatus { delivery_id: String::new(), event: String::new(), state: DeliveryState::Pending, attempts: 0, last_status: None, last_error: None },
        };
        let task = self.update_task(&id, |task| task.deliveries.push(delivery)).expect("registered task");
        WebhookQueue {
            store: Arc::downgrade(&self.store),
            reporter: self.issues.clone(),
            target,
            client: task.owner,
            session_id: task.session_id,
            task_id: id,
            index: task.deliveries.len() - 1,
            policy: RetryPolicy { max_attempts: self.config.webhook_max_attempts, ..Default::default() },
        }
    }

    pub fn create_session(&self, client: &Client, req: SessionRequest) -> Result<Arc<SessionHandle>> {
        self.create_inner(client, req, false)
    }

    fn request_profile(&self, client: &Client, req: &SessionRequest) -> Result<(String, &Profile)> {
        let name = req.profile.clone().or_else(|| client.profiles.first().cloned()).ok_or_else(|| anyhow::anyhow!("client has no profiles"))?;
        anyhow::ensure!(client.profiles.contains(&name), "profile '{name}' is not allowed for client '{}'", client.name);
        let p = self.config.profiles.get(&name).ok_or_else(|| anyhow::anyhow!("unknown profile '{name}'"))?;
        Ok((name, p))
    }

    fn request_target(&self, p: &Profile, name: &str, req: &SessionRequest) -> Result<SessionTarget> {
        let explicit = req.model.is_some();
        let model = match &req.model {
            Some(m) if !Config::model_allowed(p, m) => bail!("model '{m}' is not allowed in profile '{name}' (allowedModels)"),
            Some(m) => m,
            None => p.model.as_ref().unwrap_or(&self.config.default_model),
        };
        let provider = select_provider(req.provider.as_deref(), p.provider.as_deref(), model, &self.default_provider);
        let model = if explicit || p.model.is_some() { model.clone() } else { self.default_model_for(provider) };
        if !Config::model_allowed(p, &model) {
            bail!("default model '{model}' is not in profile '{name}' allowedModels");
        }
        let account = match &req.account {
            Some(a) if !self.account_allowed(p, provider, a) => bail!(AccountNotAllowed { account: a.clone(), profile: name.into() }),
            Some(a) => a,
            None => self.profile_account(p, provider),
        };
        Ok(SessionTarget { model, explicit, key: AccountKey::new(provider, account) })
    }

    /// Deferred RPC must still reject invalid startup options before reading stdin.
    pub(crate) fn preflight_session(&self, client: &Client, req: &SessionRequest) -> Result<()> {
        let (name, p) = self.request_profile(client, req)?;
        req.validate_limits()?;
        let target = self.request_target(p, &name, req)?;
        self.provider(&target.key.provider, &target.key.account)?;
        Ok(())
    }

    /// cwd 只能在创建时选择。已有会话上的 cwd 仅用于断言，不改变工具和上下文边界。
    pub(crate) fn check_session_cwd(&self, h: &SessionHandle, requested: Option<&Path>) -> Result<()> {
        let Some(requested) = requested else { return Ok(()) };
        let p = &self.config.profiles[&h.profile];
        resolve_cwd(&h.profile, p, Some(requested)).and_then(|pair| if pair.cwd == h.cwd { Ok(()) } else { Err(CwdError::Mismatch) }).inspect_err(|e| self.trace_cwd_rejection(&h.profile, p, e))?;
        Ok(())
    }

    fn cwd_policy(p: &Profile) -> &'static str {
        if p.allows_any_workspace() {
            "any"
        } else {
            "list"
        }
    }

    fn trace_cwd_rejection(&self, profile: &str, p: &Profile, error: &CwdError) {
        tracing::info!(profile = %self.issues.redact(profile).escape_debug(), cwd_policy = Self::cwd_policy(p), cwd_decision = error.decision(), "session cwd rejected");
    }

    fn log_path(&self, path: &Path) -> String {
        self.issues.redact(&path.to_string_lossy()).escape_debug().to_string()
    }

    /// 准入检查：关机、并发恢复（返回已在内存里的会话）、会话数上限。
    fn admit(&self, sessions: &mut HashMap<String, Arc<SessionHandle>>, client: &Client, restoring: Option<&str>) -> Result<Option<Arc<SessionHandle>>> {
        anyhow::ensure!(!self.is_shutting_down(), "server is shutting down");
        if let Some(existing) = restoring.and_then(|id| sessions.get(id)) {
            anyhow::ensure!(existing.owner == client.name, "session id collision");
            return Ok(Some(existing.clone()));
        }
        let cap = self.config.max_sessions_per_client;
        if cap != 0 && sessions.values().filter(|h| h.owner == client.name).count() >= cap {
            Self::evict_idle_from(sessions, Instant::now(), Some(&client.name));
            if sessions.values().filter(|h| h.owner == client.name).count() >= cap {
                self.issues
                    .report(IssueEvent::new(Severity::Warn, "session_limit", "session", "Client session limit reached").scope(IssueScope { client: Some(client.name.clone()), ..Default::default() }));
                return Err(TooManySessions.into());
            }
        }
        Ok(None)
    }

    /// 同步创建会话，会访问文件系统；HTTP 使用 [`Hub::create_session_async`]。
    pub(crate) fn create_inner(&self, client: &Client, req: SessionRequest, ephemeral: bool) -> Result<Arc<SessionHandle>> {
        let prepared = self.prepare_session(client, req, ephemeral, None)?;
        self.register_session(client, prepared)
    }

    /// 登记 [`Hub::prepare_session`] 的结果。准备期间没有持锁，所以在插入的同一把锁内重新做准入检查：上限因此仍然精确，
    /// 并发恢复同一会话时使用先登记的那个。
    pub(crate) fn register_session(&self, client: &Client, prepared: Prepared) -> Result<Arc<SessionHandle>> {
        let mut new = match prepared {
            Prepared::Existing(h) => return Ok(h),
            Prepared::New(new) => new,
        };
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(existing) = self.admit(&mut sessions, client, Some(&new.handle.id))? {
            return Ok(existing);
        }
        new.fresh_file = None;
        sessions.insert(new.handle.id.clone(), new.handle.clone());
        Ok(new.handle.clone())
    }

    /// 校验请求并构造会话，但不登记：新建，或（`restore`）用持久化的 JSONL 重建——沿用原 id、历史和已确定的路由，
    /// 追加写入同一文件。路径解析、上下文文件和会话文件都可能卡住（macOS TCC、失联的网络盘），
    /// 所以这里只在准入检查时短暂持有 map 锁：持锁访问文件系统会让一个坏路径冻结所有会话。
    pub(crate) fn prepare_session(&self, client: &Client, mut req: SessionRequest, ephemeral: bool, restore: Option<Restore>) -> Result<Prepared> {
        if let Some(existing) = self.admit(&mut self.sessions.lock().unwrap(), client, restore.as_ref().map(|r| r.store.id.as_str()))? {
            return Ok(Prepared::Existing(existing));
        }
        let (profile_name, p) = self.request_profile(client, &req)?;
        req.validate_limits()?;

        let allowed = expand_tools(&p.tools)?;
        let selected = match req.tools.take() {
            Some(t) => {
                // `mcp__…` 名字（可带 `*`）选择 MCP 工具，由 McpManager::session_tools 校验
                if let Some(bad) = t.iter().find(|n| !allowed.contains(n) && !crate::mcp::tool::is_mcp_name(n)) {
                    bail!("tool '{bad}' is not enabled in profile '{profile_name}'");
                }
                t
            }
            None => allowed,
        };
        if (req.system_prompt.is_some() || req.append_system_prompt.is_some()) && !p.allow_system_prompt_override {
            bail!("profile '{profile_name}' does not allow system prompt override");
        }
        if !req.caller_tools.is_empty() && !p.allow_caller_tools {
            bail!("profile '{profile_name}' does not allow caller tools");
        }

        let id = restore.as_ref().map(|r| r.store.id.clone()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        let restored = restore.is_some();
        let ResolvedCwd { cwd, session_root, decision } = resolve_cwd(&profile_name, p, req.cwd.as_deref())
            .and_then(|mut pair| {
                if let Some(r) = &restore {
                    pair.restore_root(r.store.meta())?;
                }
                Ok(pair)
            })
            .inspect_err(|e| self.trace_cwd_rejection(&profile_name, p, e))?;
        let SessionTarget { model, explicit, key } = self.request_target(p, &profile_name, &req)?;
        let provider_id = key.provider.as_str();
        let account = key.account;
        let ctx = ToolContext {
            cwd: cwd.clone(),
            http_allow_hosts: p.http_allow_hosts.clone(),
            shell_env: p.shell_env.clone(),
            fs_timeout: self.fs_timeout,
            search_timeout: Duration::from_secs(self.config.search_timeout_secs),
        };
        let (requested_mcp, builtin): (Vec<String>, Vec<String>) = selected.iter().cloned().partition(|n| crate::mcp::tool::is_mcp_name(n));
        let mut tools: Vec<Arc<dyn AgentTool>> = self.registry.build(&builtin, &ctx)?;
        let caller_tools: Vec<String> = req.caller_tools.iter().map(|t| t.name.clone()).collect();
        for spec in req.caller_tools {
            if tools.iter().any(|t| t.name() == spec.name) {
                bail!("caller tool '{}' collides with a built-in tool", spec.name);
            }
            let tool = CallbackTool::new(spec, id.clone(), self.http.clone());
            #[cfg(test)]
            let tool = CallbackTool { timeout: self.callback_timeout.unwrap_or(tool.timeout), ..tool };
            tools.push(Arc::new(tool));
        }

        let meta = Arc::new(crate::usage::UsageMeta { caller: client.name.clone(), profile: Some(profile_name.clone()), session_id: Some(id.clone()) });
        let provider = self.session_provider(p, provider_id, &account, meta)?;
        // MCP 工具（会话创建时的快照）；只有 Anthropic 的工具结果支持图片
        for tool in self.mcp.session_tools(&profile_name, &requested_mcp, provider_id == "anthropic")? {
            if tools.iter().any(|t| t.name() == tool.name()) {
                bail!("caller tool '{}' collides with an MCP tool", tool.name());
            }
            tools.push(tool);
        }
        // 优先级：请求 / CLI 显式 effort > 模型自带默认（gpt-6.3-astra = xhigh，仅新建会话）> profile reasoningEffort > 全局 defaultReasoningEffort。
        // 恢复的会话沿用文件里保存的请求值，不套用模型默认。
        let model_default = if restore.is_none() { agent_ai::models::preferred_default_effort(provider_id, &model) } else { None };
        let requested_effort = req.reasoning_effort.or(model_default).or(p.reasoning_effort).or(self.config.default_reasoning_effort);
        let deep_spec = self.deep_model_spec(p, provider_id);
        let llm = self.llm_settings(p, provider_id, &account, req.stream_idle_timeout_secs, req.llm_max_retries);
        let depth = req.depth.unwrap_or(if p.auto_route { Depth::Auto } else { Depth::Standard });
        let dynamic = Arc::new(SessionDynamic {
            session_id: id.clone(),
            provider_id: provider_id.into(),
            account_key: AccountKey::new(provider_id, &account),
            provider: provider.clone(),
            model: Shared::new(model.clone()),
            reasoning: Shared::new(None),
            effort: Mutex::new((requested_effort, None)),
            routing: Mutex::new(Routing {
                depth,
                model: model.clone(),
                base_model: model.clone(),
                deep_model: deep_spec.clone(),
                auto: false,
                reason: "explicit model".into(),
                usage: None,
                decided: false,
                explicit,
            }),
            deep_spec,
            router_model: p.router_model.clone().unwrap_or_else(|| model.clone()),
            catalog: self.models_cache.clone(),
            issues: self.issues.clone(),
            issue_scope: Mutex::new(IssueScope {
                client: Some(client.name.clone()),
                session_id: Some(id.clone()),
                profile: Some(profile_name.clone()),
                model: Some(model.clone()),
                provider: Some(provider_id.into()),
                account: Some(account.clone()),
                ..Default::default()
            }),
            last_call: Mutex::new(None),
            prompted: AtomicBool::new(false),
            effort_warned: Mutex::new(None),
            llm,
        });
        match restore.as_ref().and_then(|r| r.routing.clone()) {
            // 恢复：路由已在原会话里确定，不再重新路由
            Some(mut routing) if routing.decided => {
                routing.explicit = explicit;
                dynamic.set_model(routing.model.clone());
                *dynamic.routing.lock().unwrap() = routing;
            }
            _ => dynamic.plan(),
        }
        if restore.as_ref().is_some_and(|r| r.prompted) {
            dynamic.prompted.store(true, Ordering::Relaxed);
        }
        dynamic.apply_effort(requested_effort);
        let api = if provider_id == "openai" { req.api.or(p.api).unwrap_or(self.config.default_api) } else { agent_ai::Api::Auto };
        let system_prompt = crate::prompt::build(crate::prompt::PromptInput {
            custom: req.system_prompt.as_deref().or(p.system_prompt.as_deref()),
            append: &[p.append_system_prompt.as_deref().unwrap_or(""), req.append_system_prompt.as_deref().unwrap_or("")],
            tools: &tools,
            cwd: &cwd,
            root: &session_root,
            load_context_files: p.load_context_files,
        });
        let prompt_sha256 = crate::config::sha256_hex(&system_prompt);
        let (store, history, created_at, compacted) = match restore {
            Some(mut r) => {
                if r.store.meta().session_root.is_none() {
                    // Pin legacy sessions once, without rewriting the original header.
                    r.store.update_meta(&SessionMeta { cwd: Some(cwd.clone()), session_root: Some(session_root.clone()), ..Default::default() })?;
                }
                if r.store.meta().system_prompt_sha256.as_ref().is_some_and(|h| *h != prompt_sha256) {
                    tracing::info!(session_id = %id, "system prompt changed since the session was created (profile or context files changed); using the current prompt");
                }
                (Some(r.store), r.history, r.created_at, r.compacted)
            }
            None => {
                let store = match &self.session_dir {
                    Some(dir) => {
                        let meta = SessionMeta {
                            client: Some(client.name.clone()),
                            provider: Some(provider_id.into()),
                            account: Some(account.clone()),
                            model: Some(dynamic.model.get()),
                            explicit_model: Some(explicit),
                            api: req.api.map(|a| a.as_str().to_string()),
                            cwd: Some(cwd.clone()),
                            session_root: Some(session_root.clone()),
                            requested_reasoning_effort: requested_effort,
                            reasoning_effort: dynamic.reasoning.get(),
                            routing: serde_json::to_value(&*dynamic.routing.lock().unwrap()).ok(),
                            tools: Some(selected.clone()),
                            system_prompt: req.system_prompt.clone(),
                            append_system_prompt: req.append_system_prompt.clone(),
                            system_prompt_sha256: Some(prompt_sha256),
                            caller_tools: (!caller_tools.is_empty()).then(|| caller_tools.clone()),
                            ephemeral: ephemeral.then_some(true),
                            tool_approval: req.tool_approval.as_ref().and_then(|t| serde_json::to_value(t).ok()),
                            max_turns: req.max_turns,
                            on_max_turns: req.on_max_turns.map(|m| m.as_str().to_string()),
                            max_turns_ask_timeout_secs: req.max_turns_ask_timeout_secs,
                            stream_idle_timeout_secs: req.stream_idle_timeout_secs,
                            llm_max_retries: req.llm_max_retries,
                            title: None,
                        };
                        Some(Session::create_with_id(&dir.join(&client.name), &id, &profile_name, meta)?)
                    }
                    None => None,
                };
                (store, vec![], unix_ms(), false)
            }
        };
        let persisted = store.is_some();
        let fresh_file = store.as_ref().filter(|_| !restored).map(|s| s.path.clone());
        let hooks = Arc::new(crate::sessions::SessionHooks::new(crate::sessions::HooksInit {
            store,
            fs_timeout: self.fs_timeout,
            dynamic: dynamic.clone(),
            settings: crate::compaction::CompactionSettings::resolve(&self.config.compaction, p.compaction.as_ref()),
            context_window: p.context_window,
            overhead_tokens: crate::sessions::overhead_tokens(&system_prompt, &tools),
            api,
            llm_max_retries: Some(llm.llm_max_retries),
            created_at,
            usage_floor: if compacted { history.len() } else { 0 },
            title: history.iter().find_map(crate::sessions::title_of),
        }));
        let hook = dynamic.clone();
        let approval = crate::approvals::gate(self.config.tool_approval_of(p), req.tool_approval);
        let max_turns = req.max_turns.unwrap_or(p.max_turns);
        let on_max_turns = req.on_max_turns.unwrap_or(p.on_max_turns);
        let ask_timeout_secs = req.max_turns_ask_timeout_secs.unwrap_or(p.max_turns_ask_timeout_secs);
        let config = LoopConfig {
            provider,
            model: dynamic.model.clone(),
            system_prompt: Some(system_prompt),
            tools,
            reasoning: dynamic.reasoning.clone(),
            api,
            steering: Default::default(),
            follow_up: Default::default(),
            max_turns: max_turns.into(),
            turn_gate: Arc::new(agent_core::TurnGate::new(on_max_turns, Duration::from_secs(ask_timeout_secs))),
            max_tokens: p.max_output_tokens,
            token_budget: p.token_budget,
            llm_max_retries: Some(llm.llm_max_retries),
            stream_idle_timeout: llm.stream_idle_timeout_override,
            run_timeout: p.run_timeout_secs.map(std::time::Duration::from_secs),
            before_run: Some(Arc::new(move |messages, emit| Box::pin(hook.clone().route_first_run(messages, emit)))),
            approval,
            hooks: Some(hooks.clone()),
        };
        tracing::info!(
            session_id = %id, bot = %client.name, profile = %profile_name, provider = provider_id, account = %account,
            cwd = %self.log_path(&cwd), session_root = %self.log_path(&session_root), cwd_policy = Self::cwd_policy(p), cwd_decision = decision,
            model = %config.model.get(), depth = depth.as_str(), reasoning_effort = config.reasoning.get().map(|l| l.as_str()).unwrap_or("-"),
            api = %self.effective_api(&config), tools = ?config.tools.iter().map(|t| t.name().to_string()).collect::<Vec<_>>(),
            tool_approval = config.approval.is_some(), max_turns, on_max_turns = on_max_turns.as_str(), max_turns_ask_timeout_secs = ask_timeout_secs,
            stream_idle_timeout_secs = llm.stream_idle_timeout_secs, llm_max_retries = llm.llm_max_retries, persisted, restored, "session created"
        );
        self.warn_short_timeouts(&id, &profile_name, p, llm.stream_idle_timeout_secs);
        let handle = Arc::new(SessionHandle {
            issues: self.issues.clone(),
            issue_targets: client.resolved_webhooks.iter().filter(|t| t.wants("issues")).cloned().collect(),
            run_generation: std::sync::atomic::AtomicU64::new(0),
            claims: Default::default(),
            caller_tools,
            observing: AtomicBool::new(false),
            id,
            owner: client.name.clone(),
            profile: profile_name,
            account,
            cwd,
            session_root,
            agent: Agent::new(config, history),
            dynamic,
            hooks,
            last_activity: Mutex::new(Instant::now()),
            idle_ttl: Duration::from_secs(if ephemeral { self.config.chat_session_ttl_secs } else { self.config.session_idle_ttl_secs }),
            ephemeral,
        });
        Ok(Prepared::New(NewSession { handle, fresh_file }))
    }

    /// 只返回属于该 client 的会话；别的 bot 的会话一律当作不存在。
    pub fn get(&self, client: &Client, id: &str) -> Option<Arc<SessionHandle>> {
        self.sessions.lock().unwrap().get(id).filter(|h| h.owner == client.name).cloned()
    }

    /// HTTP 提交与删除/清理共用 map 锁：已取出的旧 handle 不能在删除后重新启动。
    pub fn submit(&self, client: &Client, id: &str, text: String, mode: Option<&str>) -> Option<Submission> {
        let sessions = self.sessions.lock().unwrap();
        if self.is_shutting_down() {
            return None;
        }
        let h = sessions.get(id).filter(|h| h.owner == client.name)?;
        Some(h.submit_message(Message::user_text(text), mode))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn remove(&self, client: &Client, id: &str) -> bool {
        self.remove_handle(client, id).is_some()
    }

    /// 从内存删除自己的会话并中止运行；返回被删除的 handle。
    pub(crate) fn remove_handle(&self, client: &Client, id: &str) -> Option<Arc<SessionHandle>> {
        let mut sessions = self.sessions.lock().unwrap();
        if !sessions.get(id).is_some_and(|h| h.owner == client.name) {
            return None;
        }
        let h = sessions.remove(id).unwrap();
        h.close();
        // 运行结束后的延迟退订依赖 handle 还在；仍持有 sessions 锁，不会误删同一 id 重新恢复后的订阅
        self.issues.unsubscribe(&crate::issues::ScopeKey::Session(h.id.clone()));
        tracing::info!(session_id = %h.id, bot = %h.owner, "session deleted from memory");
        Some(h)
    }

    /// 关机时禁止新会话/提交，取消全部运行并等待持久化完成；释放 handle 后 SSE 也会结束。
    pub async fn abort_all(&self) {
        let sessions: Vec<_> = {
            let mut sessions = self.sessions.lock().unwrap();
            self.shutting_down.store(true, Ordering::Relaxed);
            sessions.drain().map(|(_, h)| h).collect()
        };
        let n = sessions.iter().filter(|h| h.agent.is_running()).count();
        let m = self.store.tasks.lock().unwrap().values().filter(|t| t.status == TaskStatus::Running).count();
        if n > 0 || m > 0 {
            self.issues.report(IssueEvent::new(Severity::Warn, "shutdown_inflight", "runtime", "Shutdown with in-flight work").details(serde_json::json!({"sessions": n, "tasks": m})));
        }
        for h in &sessions {
            h.close();
        }
        let grace = Duration::from_secs(self.config.shutdown_grace_secs);
        let _ = tokio::time::timeout(grace, async {
            // 一个 run 可能卡在自己的会话文件上：过了一半时间就先为其它会话补写和投递，再继续等它
            if tokio::time::timeout(grace / 2, self.settled(&sessions)).await.is_err() {
                self.save_and_deliver(&sessions).await;
                self.settled(&sessions).await;
            }
            self.save_and_deliver(&sessions).await;
        })
        .await;
        for h in &sessions {
            h.hooks.warn_unsaved();
        }
    }

    /// 等这些（已经关闭的）会话的 run 和所有任务结束。
    async fn settled(&self, sessions: &[Arc<SessionHandle>]) {
        for h in sessions {
            h.settled().await;
        }
        while self.store.tasks.lock().unwrap().values().any(|t| t.status == TaskStatus::Running) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 关机前最后的补写和投递。同时进行：卡住的会话文件不能占用发送 issue 和 webhook 的时间。
    async fn save_and_deliver(&self, sessions: &[Arc<SessionHandle>]) {
        let saves = futures::future::join_all(sessions.iter().map(|h| h.hooks.save_queued()));
        let deliveries = async {
            self.issues.flush(Duration::from_secs(self.config.shutdown_grace_secs)).await;
            self.store.flush().await;
        };
        tokio::join!(saves, deliveries);
    }

    pub fn evict_idle(&self, now: Instant) -> usize {
        self.store.tasks.lock().unwrap().retain(|_, t| {
            t.finished.map_or_else(
                || t.finished_at.is_none_or(|finished| unix_ms().saturating_sub(finished) <= self.config.task_ttl_secs.saturating_mul(1000)),
                |finished| now.saturating_duration_since(finished) <= Duration::from_secs(self.config.task_ttl_secs),
            )
        });
        let mut sessions = self.sessions.lock().unwrap();
        // 先清理：离开内存的会话之后可能马上被恢复，那时不能再有它的写入
        let evicted = Self::evict_idle_from(&mut sessions, now, None);
        for h in sessions.values().filter(|h| h.hooks.has_unsaved()).cloned() {
            tokio::spawn(async move { h.hooks.save_queued().await });
        }
        evicted
    }

    fn evict_idle_from(sessions: &mut HashMap<String, Arc<SessionHandle>>, now: Instant, owner: Option<&str>) -> usize {
        let before = sessions.len();
        sessions.retain(|_, h| {
            if owner.is_some_and(|o| o != h.owner) || h.idle_ttl.is_zero() {
                return true;
            }
            let activity = h.last_activity.lock().unwrap();
            if h.agent.is_running() || now.saturating_duration_since(*activity) <= h.idle_ttl || h.hooks.awaits_file() {
                return true;
            }
            tracing::info!(session_id = %h.id, bot = %h.owner, ephemeral = h.ephemeral, "idle session evicted; persisted JSONL files retained");
            h.hooks.warn_unsaved();
            false
        });
        before - sessions.len()
    }

    /// 两类 TTL 独立；普通会话关闭过期时仍然清理 chat 会话。
    pub fn sweep_interval(&self) -> Option<Duration> {
        [self.config.session_idle_ttl_secs, self.config.chat_session_ttl_secs, self.config.task_ttl_secs.max(1)].into_iter().filter(|ttl| *ttl != 0).min().map(|ttl| Duration::from_secs(ttl.min(60)))
    }

    /// 实时模型列表（缓存 10 分钟）。`all=false` 时只保留可用于对话的模型并去掉日期快照。
    pub async fn list_models(&self, all: bool) -> Result<Vec<ProviderModel>> {
        self.list_models_filtered(all, None, None).await
    }

    /// `account` 需要同时给出 `provider`；不指定账号时每个 provider 只查默认账号（目录通常一致，避免 N 倍请求）。
    pub async fn list_models_filtered(&self, all: bool, provider: Option<&str>, account: Option<&str>) -> Result<Vec<ProviderModel>> {
        anyhow::ensure!(account.is_none() || provider.is_some(), "account filter requires provider");
        let mut targets: Vec<AccountKey> = vec![];
        match (provider, account) {
            (Some(id), Some(a)) => {
                self.provider(id, a)?;
                targets.push(AccountKey::new(id, a));
            }
            _ => {
                if let Some(id) = provider {
                    self.provider(id, self.default_account(id))?;
                }
                let ids: BTreeSet<&str> = self.providers.keys().map(|k| k.provider.as_str()).filter(|id| provider.is_none_or(|f| f == *id)).collect();
                for id in ids {
                    let default = AccountKey::new(id, self.default_account(id));
                    let key = if self.providers.contains_key(&default) { default } else { self.providers.keys().find(|k| k.provider == id).cloned().expect("loaded provider") };
                    targets.push(key);
                }
            }
        }
        let mut result = vec![];
        for key in targets {
            let provider = &self.providers[&key];
            for model in &cached_models(&self.models_cache, &key, &**provider).await? {
                if all || key.provider != "openai" || (agent_ai::models::is_chat_model(&model.id) && !agent_ai::models::is_snapshot(&model.id)) {
                    result.push(ProviderModel { provider: key.provider.clone(), account: key.account.clone(), model: model.clone() });
                }
            }
        }
        Ok(result)
    }

    /// 会话预计使用的 API（auto 按模型解析；非 OpenAI provider 返回 "n/a"）。运行时若被迫切换，以消息里的 `api` 为准。
    pub fn effective_api(&self, cfg: &LoopConfig) -> &'static str {
        if cfg.provider.id() != "openai" {
            return "n/a";
        }
        match cfg.api {
            agent_ai::Api::Auto => agent_ai::default_api(&cfg.model.get()).as_str(),
            a => a.as_str(),
        }
    }

    /// 已加载的 (provider, account) 实例。错误信息只说明请求的账号本身，不列出其它账号、不含启动错误细节。
    pub fn provider(&self, id: &str, account: &str) -> Result<Arc<dyn Provider>> {
        crate::config::validate_provider(id)?;
        let key = AccountKey::new(id, account);
        if let Some(p) = self.providers.get(&key) {
            return Ok(p.clone());
        }
        if self.unavailable.contains_key(&key) {
            bail!("account '{account}' of provider {id} is unavailable (it failed to load at startup; see server logs)");
        }
        if account == self.default_account(id) && !self.providers.keys().any(|k| k.provider == id) {
            bail!(not_configured(id));
        }
        bail!("account '{account}' is not configured for provider {id}")
    }

    /// provider 的默认账号（providers.<id>.defaultAccount，缺省 "default"）。
    pub fn default_account(&self, id: &str) -> &str {
        self.config.default_account_of(id)
    }

    /// 该 provider 已加载的账号名（排序）。
    pub fn accounts_of(&self, id: &str) -> Vec<String> {
        self.providers.keys().filter(|k| k.provider == id).map(|k| k.account.clone()).collect()
    }

    /// profile 在该 provider 下的默认账号：profile.account 只对 profile 自己的 provider 生效，其它 provider 用其默认账号。
    pub fn profile_account<'a>(&'a self, p: &'a Profile, provider_id: &str) -> &'a str {
        match &p.account {
            Some(a) if self.profile_provider(p) == provider_id => a,
            _ => self.default_account(provider_id),
        }
    }

    /// 调用方能否为该 profile 选择此账号：自身账号总是允许；allowedAccounts 只对 profile 自己的 provider 生效；
    /// `*` = 该 provider 所有已加载账号。未知账号与不允许的账号同样返回 false（不泄露账号是否存在）。
    pub fn account_allowed(&self, p: &Profile, provider_id: &str, account: &str) -> bool {
        if account == self.profile_account(p, provider_id) {
            return true;
        }
        if self.profile_provider(p) != provider_id {
            return false;
        }
        match &p.allowed_accounts {
            Some(list) if list.iter().any(|a| a == "*") => self.providers.contains_key(&AccountKey::new(provider_id, account)),
            Some(list) => list.iter().any(|a| a == account),
            None => false,
        }
    }

    /// /v1/profiles 展示用：`None` 展开为 `[account]`，`*` 展开为该 provider 已加载的账号。
    pub fn allowed_accounts(&self, p: &Profile) -> Vec<String> {
        let id = self.profile_provider(p);
        let own = self.profile_account(p, id).to_string();
        match &p.allowed_accounts {
            None => vec![own],
            Some(list) if list.iter().any(|a| a == "*") => {
                let mut all = self.accounts_of(id);
                if !all.contains(&own) {
                    all.insert(0, own);
                }
                all
            }
            Some(list) => list.clone(),
        }
    }

    /// failover 链（不含主账号）：profile.fallbackAccounts（profile 自己的 provider）> 账号级 fallbackAccounts。
    pub fn fallback_accounts(&self, p: &Profile, provider_id: &str, account: &str) -> Vec<String> {
        let configured = match &p.fallback_accounts {
            Some(list) if self.profile_provider(p) == provider_id => list.clone(),
            _ => self.config.account_config(provider_id, account).map(|a| a.fallback_accounts).unwrap_or_default(),
        };
        let mut chain: Vec<String> = vec![];
        for a in configured {
            if a != account && !chain.contains(&a) {
                chain.push(a);
            }
        }
        chain
    }

    /// 会话使用的 provider：主账号 + 已加载的 fallback 账号，包成 [`FailoverProvider`]（链长 1 时只负责给消息标注账号）。
    fn session_provider(&self, p: &Profile, provider_id: &str, account: &str, meta: Arc<crate::usage::UsageMeta>) -> Result<Arc<dyn Provider>> {
        let wrap = |key: AccountKey, provider: Arc<dyn Provider>| -> Arc<dyn Provider> { Arc::new(crate::usage::RecordingProvider::new(provider, key, meta.clone(), self.usage.clone())) };
        let key = AccountKey::new(provider_id, account);
        let mut chain = vec![AccountSlot { key: key.clone(), provider: wrap(key, self.provider(provider_id, account)?) }];
        for name in self.fallback_accounts(p, provider_id, account) {
            let key = AccountKey::new(provider_id, &name);
            match self.providers.get(&key) {
                Some(provider) => chain.push(AccountSlot { key: key.clone(), provider: wrap(key, provider.clone()) }),
                None => tracing::debug!(provider = provider_id, account = %name, "fallback account not loaded; skipped"),
            }
        }
        let cooldown = self.config.providers.get(provider_id).and_then(|c| c.failover_cooldown_secs).unwrap_or(crate::config::DEFAULT_FAILOVER_COOLDOWN_SECS);
        Ok(Arc::new(FailoverProvider::new(chain, self.cooldowns.clone(), Duration::from_secs(cooldown))))
    }

    pub fn profile_provider<'a>(&'a self, p: &'a Profile) -> &'a str {
        select_provider(None, p.provider.as_deref(), p.model.as_deref().unwrap_or(&self.config.default_model), &self.default_provider)
    }

    /// 没有请求/配置模型时 provider 的默认模型：providers.<id>.defaultModel > （anthropic 且全局 defaultModel 不是 Claude 时）[`crate::config::DEFAULT_CLAUDE_MODEL`] > defaultModel。
    pub fn default_model_for(&self, provider_id: &str) -> String {
        if let Some(model) = self.config.providers.get(provider_id).and_then(|p| p.default_model.clone()) {
            return model;
        }
        if provider_id == "anthropic" && !self.config.default_model.starts_with("claude-") {
            return crate::config::DEFAULT_CLAUDE_MODEL.into();
        }
        self.config.default_model.clone()
    }

    /// profile 的基础模型（与会话创建时的选择一致）。
    pub fn profile_model(&self, p: &Profile) -> String {
        p.model.clone().unwrap_or_else(|| self.default_model_for(self.profile_provider(p)))
    }

    /// 会话的 LLM 流参数。超时：请求 > profile > 账号 > provider > 全局（后三者是 provider 实例默认值，不作为请求覆盖发送，
    /// 这样 failover 账号仍用各自的配置）；重试：请求 > profile > 全局。
    pub(crate) fn llm_settings(&self, p: &Profile, provider_id: &str, account: &str, req_timeout: Option<u64>, req_retries: Option<u32>) -> LlmSettings {
        let override_secs = req_timeout.or(p.stream_idle_timeout_secs);
        let instance_secs = || self.config.account_config(provider_id, account).map_or(self.config.stream_idle_timeout_secs, |a| self.config.account_stream_idle_timeout_secs(provider_id, &a));
        LlmSettings {
            stream_idle_timeout_secs: override_secs.unwrap_or_else(instance_secs),
            stream_idle_timeout_override: override_secs.map(Duration::from_secs),
            llm_max_retries: req_retries.or(p.llm_max_retries).unwrap_or(self.config.llm_max_retries),
        }
    }

    /// 运行 / 非流式 chat 的总超时比流空闲超时还短时，空闲超时实际上不可能触发：创建会话时提示一次。
    fn warn_short_timeouts(&self, session_id: &str, profile: &str, p: &Profile, idle_secs: u64) {
        if let Some(run) = p.run_timeout_secs.filter(|run| *run < idle_secs) {
            tracing::warn!(
                issue = "none",
                session_id,
                profile,
                run_timeout_secs = run,
                stream_idle_timeout_secs = idle_secs,
                "runTimeoutSecs is shorter than streamIdleTimeoutSecs; long silent model calls end with run_timeout first"
            );
        }
        if self.config.chat_timeout_secs < idle_secs {
            tracing::debug!(
                session_id,
                profile,
                chat_timeout_secs = self.config.chat_timeout_secs,
                stream_idle_timeout_secs = idle_secs,
                "chatTimeoutSecs is shorter than streamIdleTimeoutSecs; /v1/chat (sync and async) without timeoutSecs ends after chatTimeoutSecs, before a long silent stream would hit its idle timeout (pass timeoutSecs or raise chatTimeoutSecs)"
            );
        }
    }

    /// profile 配置的深度模型；anthropic profile 默认固定为 claude-fable-5-1。
    pub fn deep_model_spec(&self, p: &Profile, provider_id: &str) -> Option<String> {
        p.deep_model.clone().or_else(|| (provider_id == "anthropic").then(|| crate::config::DEFAULT_CLAUDE_DEEP_MODEL.into()))
    }

    /// 会话视图（POST/GET/PATCH /v1/sessions）。
    pub fn session_view(&self, h: &SessionHandle) -> serde_json::Value {
        let mut view = serde_json::json!({
            "sessionId": h.id, "profile": h.profile, "cwd": h.cwd, "sessionRoot": h.session_root, "provider": h.provider_id(), "account": h.account, "model": h.model(),
            "api": h.effective_api().map(|a| a.as_str()).unwrap_or_else(|| self.effective_api(&h.agent.config)),
            "isStreaming": h.agent.is_running(),
            "tools": h.agent.config.tools.iter().map(|t| t.name().to_string()).collect::<Vec<_>>(),
            "pendingApprovals": h.pending_approvals(),
            "maxTurns": h.max_turns(),
            "turnBudget": h.turn_budget(),
            "persisted": h.hooks.path().is_some(),
            "streamIdleTimeoutSecs": h.dynamic.llm.stream_idle_timeout_secs,
            "llmMaxRetries": h.dynamic.llm.llm_max_retries,
        });
        view.as_object_mut().unwrap().extend(h.effort_fields());
        view
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.registry.names()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sessions_tests::reopen;
    use agent_ai::keychain::{mock::MockKeychain, KeychainError};

    fn config() -> Config {
        let mut cfg = Config::fallback("faux".into(), "test-token", std::env::current_dir().unwrap());
        cfg.data_dir = Some(std::env::temp_dir().join(format!("sub-bot-state-{}", uuid::Uuid::new_v4())));
        cfg.profiles.get_mut("default").unwrap().load_context_files = false;
        cfg
    }

    #[test]
    fn provider_selection_precedence() {
        for (request, profile, model, default, expected) in [
            (Some("faux"), Some("openai"), "claude-sonnet-4-5", "openai", "faux"),
            (None, Some("faux"), "claude-sonnet-4-5", "openai", "faux"),
            (None, None, "claude-sonnet-4-5", "faux", "anthropic"),
            (None, None, "gpt-4.1", "faux", "faux"),
            (None, None, "unknown", "openai", "openai"),
        ] {
            assert_eq!(select_provider(request, profile, model, default), expected);
        }
    }

    fn names(loaded: &LoadedProviders) -> Vec<String> {
        loaded.providers.keys().map(AccountKey::label).collect()
    }

    #[test]
    fn needed_keys_fail_and_unneeded_providers_are_skipped() {
        let mut cfg = config();
        let kc = MockKeychain::default();
        let load = |cfg: &Config, default| load_providers(cfg, default, KeyFiles::default(), &Reporter::noop(), |_| None, &kc, &ManagedStore::None);
        assert!(load(&cfg, "openai").err().unwrap().to_string().contains("provider openai is not configured"));
        assert_eq!(names(&load(&cfg, "faux").unwrap()), ["faux/default"]);
        cfg.profiles.get_mut("default").unwrap().provider = Some("anthropic".into());
        assert_eq!(load(&cfg, "faux").err().unwrap().to_string(), not_configured("anthropic").to_string());
        cfg.profiles.get_mut("default").unwrap().provider = None;
        cfg.profiles.get_mut("default").unwrap().model = Some("claude-sonnet-4-5".into());
        assert_eq!(load(&cfg, "faux").err().unwrap().to_string(), not_configured("anthropic").to_string());
        cfg.profiles.get_mut("default").unwrap().model = None;
        cfg.default_model = "claude-sonnet-4-5".into();
        assert_eq!(load(&cfg, "faux").err().unwrap().to_string(), not_configured("anthropic").to_string());
    }

    #[tokio::test]
    async fn optional_keys_load_and_all_loaded_keys_are_redacted() {
        let cfg = config();
        let reporter = Reporter::new(&cfg.alerts, None, vec![]);
        let providers = load_providers(
            &cfg,
            "faux",
            KeyFiles::default(),
            &reporter,
            |var| match var {
                "OPENAI_API_KEY" => Some("test-openai-value".into()),
                "ANTHROPIC_API_KEY" => Some("test-anthropic-value".into()),
                _ => None,
            },
            &MockKeychain::default(),
            &ManagedStore::None,
        )
        .unwrap();
        assert_eq!(names(&providers), ["anthropic/default", "faux/default", "openai/default"]);
        reporter.report(IssueEvent::new(Severity::Error, "llm_auth", "llm", "test-anthropic-value test-openai-value").details(serde_json::json!({"diagnostic": "test-anthropic-value"})));
        reporter.flush(Duration::from_secs(1)).await;
        let events = reporter.recent(None, 0, 100);
        assert_eq!(events[0].message, "[redacted] [redacted]");
        assert_eq!(events[0].details["diagnostic"], "[redacted]");
    }

    #[tokio::test]
    async fn keychain_and_managed_sources_load_and_are_redacted() {
        let mut cfg = config();
        cfg.providers.insert("anthropic".into(), crate::config::ProviderConfig { api_key_keychain: Some(Default::default()), ..Default::default() });
        let reporter = Reporter::new(&cfg.alerts, None, vec![]);
        let kc = MockKeychain::with([(("sub-bot", "anthropic/default"), Ok("test-keychain-value")), (("sub-bot", "openai/default"), Ok("test-managed-value"))]);
        // anthropic：配置声明的 keychain；openai：needed（默认 provider）且只有受管 Keychain 条目
        let providers = load_providers(&cfg, "openai", KeyFiles::default(), &reporter, |_| None, &kc, &ManagedStore::Keychain { service: "sub-bot".into() }).unwrap();
        assert_eq!(names(&providers), ["anthropic/default", "faux/default", "openai/default"]);
        reporter.report(IssueEvent::new(Severity::Error, "llm_auth", "llm", "test-keychain-value test-managed-value"));
        reporter.flush(Duration::from_secs(1)).await;
        assert_eq!(reporter.recent(None, 0, 100)[0].message, "[redacted] [redacted]");
        // 未 needed 且只有受管条目的 provider 不会被探测
        let providers = load_providers(&config(), "faux", KeyFiles::default(), &reporter, |_| None, &kc, &ManagedStore::Keychain { service: "sub-bot".into() }).unwrap();
        assert_eq!(names(&providers), ["faux/default"]);
    }

    #[test]
    fn keychain_failures_fail_startup_with_typed_error() {
        let mut cfg = config();
        cfg.providers.insert("anthropic".into(), crate::config::ProviderConfig { api_key_keychain: Some(Default::default()), ..Default::default() });
        // anthropic 被 profile 使用 ⇒ 其默认账号是 required
        cfg.profiles.get_mut("default").unwrap().provider = Some("anthropic".into());
        let locked = KeychainError::InteractionNotAllowed { service: "sub-bot".into(), account: "anthropic/default".into() };
        let kc = MockKeychain::with([(("sub-bot", "anthropic/default"), Err(locked.clone()))]);
        let e = load_providers(&cfg, "faux", KeyFiles::default(), &Reporter::noop(), |_| None, &kc, &ManagedStore::None).err().unwrap();
        assert_eq!(e.downcast_ref::<KeychainError>(), Some(&locked));
        // 配置声明的条目不存在 ⇒ 报 keychain not found，而不是回落
        let e = load_providers(&cfg, "faux", KeyFiles::default(), &Reporter::noop(), |_| None, &MockKeychain::default(), &ManagedStore::None).err().unwrap();
        assert_eq!(e.to_string(), "keychain item not found (service=sub-bot, account=anthropic/default)");
        // 没有 profile 使用 anthropic ⇒ 可选：不阻止启动，标记 unavailable
        cfg.profiles.get_mut("default").unwrap().provider = None;
        let loaded = load_providers(&cfg, "faux", KeyFiles::default(), &Reporter::noop(), |_| None, &kc, &ManagedStore::None).unwrap();
        assert_eq!(names(&loaded), ["faux/default"]);
        assert!(loaded.unavailable.contains_key(&AccountKey::from("anthropic")));
        // needed provider 的受管存储锁定 ⇒ 报 keychain 错误；未找到 ⇒ not configured
        let kc = MockKeychain::with([(("sub-bot", "openai/default"), Err(KeychainError::Denied { service: "sub-bot".into(), account: "openai/default".into() }))]);
        let managed = ManagedStore::Keychain { service: "sub-bot".into() };
        let e = load_providers(&config(), "openai", KeyFiles::default(), &Reporter::noop(), |_| None, &kc, &managed).err().unwrap();
        assert!(matches!(e.downcast_ref::<KeychainError>(), Some(KeychainError::Denied { .. })));
        let e = load_providers(&config(), "openai", KeyFiles::default(), &Reporter::noop(), |_| None, &MockKeychain::default(), &managed).err().unwrap();
        assert_eq!(e.to_string(), not_configured("openai").to_string());
    }

    /// 授权对话框无人响应：读取被阻塞 ⇒ grace 后 WARN + keychain_waiting issue，超时后 typed `KeychainError::Timeout`。
    #[tokio::test]
    async fn slow_keychain_read_warns_and_times_out() {
        let mut cfg = config();
        cfg.keychain_timeout_secs = 1;
        cfg.providers.insert("anthropic".into(), crate::config::ProviderConfig { api_key_keychain: Some(Default::default()), ..Default::default() });
        cfg.profiles.get_mut("default").unwrap().provider = Some("anthropic".into());
        let reporter = Reporter::new(&cfg.alerts, None, vec![]);
        let slow = Arc::new(MockKeychain::with([(("sub-bot", "anthropic/default"), Ok("test-slow-value"))]).delayed(Duration::from_secs(30)));
        let kc = timed_keychain(slow.clone(), cfg.keychain_timeout_secs, Duration::from_millis(100), reporter.clone());
        let (logs, guard) = capture_with_issues(&reporter);
        let started = Instant::now();
        let e = load_providers(&cfg, "faux", KeyFiles::default(), &reporter, |_| None, &kc, &ManagedStore::None).err().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(guard);
        let timeout = KeychainError::Timeout { service: "sub-bot".into(), account: "anthropic/default".into(), secs: 1 };
        assert_eq!(e.downcast_ref::<KeychainError>(), Some(&timeout));
        // serve 启动失败显示这条具体错误（typed allowlist）
        let (message, event) = crate::startup_failure(Some(&e));
        assert_eq!(message, timeout.to_string());
        assert!(message.contains("no answer from macOS Keychain within 1s"), "{message}");
        assert_eq!(event.details, serde_json::json!({"reason": "keychain"}));
        let hint = "waiting for macOS Keychain authorization for sub-bot/anthropic/default — check for a dialog on the Mac's screen and choose \"Always Allow\"; then run `sub-bot keys reauth` once so later upgrades need no re-authorization";
        let logs = logs.0.lock().unwrap().clone();
        assert_eq!(logs.iter().filter(|l| l.contains(hint)).count(), 1, "{logs:?}");
        reporter.flush(Duration::from_secs(1)).await;
        let events = reporter.recent(None, 0, 100);
        // 只有一条 typed keychain_waiting：WARN 日志带 issue="typed"，不会再被 IssuesLayer 转成 log_warn 重复上报
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(!events.iter().any(|e| e.kind == "log_warn"), "{events:?}");
        let waiting: Vec<_> = events.iter().filter(|e| e.kind == "keychain_waiting").collect();
        assert_eq!(waiting.len(), 1, "{events:?}");
        assert_eq!((waiting[0].severity, waiting[0].message.as_str()), (Severity::Warn, hint));
        assert_eq!(waiting[0].details, serde_json::json!({"service": "sub-bot", "account": "anthropic/default"}));
        // 可选账号超时只让该账号不可用，启动继续
        cfg.profiles.get_mut("default").unwrap().provider = None;
        let loaded = load_providers(&cfg, "faux", KeyFiles::default(), &Reporter::noop(), |_| None, &kc, &ManagedStore::None).unwrap();
        assert_eq!(names(&loaded), ["faux/default"]);
        assert_eq!(loaded.unavailable.get(&AccountKey::from("anthropic")), Some(&timeout.to_string()));
    }

    #[tokio::test]
    async fn fast_keychain_read_does_not_warn() {
        let mut cfg = config();
        cfg.providers.insert("anthropic".into(), crate::config::ProviderConfig { api_key_keychain: Some(Default::default()), ..Default::default() });
        cfg.profiles.get_mut("default").unwrap().provider = Some("anthropic".into());
        let reporter = Reporter::new(&cfg.alerts, None, vec![]);
        let fast = Arc::new(MockKeychain::with([(("sub-bot", "anthropic/default"), Ok("test-fast-value"))]));
        let kc = timed_keychain(fast, 1, Duration::from_millis(100), reporter.clone());
        let (logs, guard) = capture_all();
        let loaded = load_providers(&cfg, "faux", KeyFiles::default(), &reporter, |_| None, &kc, &ManagedStore::None).unwrap();
        drop(guard);
        assert_eq!(names(&loaded), ["anthropic/default", "faux/default"]);
        assert!(!logs.0.lock().unwrap().iter().any(|l| l.contains("waiting for macOS Keychain")));
        reporter.flush(Duration::from_secs(1)).await;
        assert!(!reporter.recent(None, 0, 100).iter().any(|e| e.kind == "keychain_waiting"));
    }

    struct CatalogProvider(&'static str);
    impl Provider for CatalogProvider {
        fn id(&self) -> &str {
            self.0
        }
        fn stream(&self, req: agent_ai::Request, cancel: tokio_util::sync::CancellationToken) -> agent_ai::EventStream {
            FauxProvider.stream(req, cancel)
        }
        fn list_models(&self) -> futures::future::BoxFuture<'_, Result<Vec<ModelInfo>, String>> {
            Box::pin(async { Ok(["gpt-4.1", "gpt-4.1-2025-04-14", "text-embedding-3-small"].into_iter().map(|id| agent_ai::models::info_for(id.into(), None, None)).collect()) })
        }
    }

    #[tokio::test]
    async fn merged_catalog_filters_only_openai_and_sessions_use_selected_provider() {
        let mut cfg = config();
        cfg.profiles.get_mut("default").unwrap().reasoning_effort = Some(ThinkingLevel::High);
        cfg.profiles.get_mut("default").unwrap().api = Some(agent_ai::Api::Chat);
        let mut hub = Hub::new(cfg, "faux", None, None).unwrap();
        let inner = Arc::get_mut(&mut hub).unwrap();
        inner.providers.insert("openai".into(), Arc::new(CatalogProvider("openai")));
        inner.providers.insert("anthropic".into(), Arc::new(CatalogProvider("anthropic")));
        let models = hub.list_models(false).await.unwrap();
        assert_eq!(models.len(), 5);
        let json = serde_json::to_value(&models).unwrap();
        assert_eq!(json[0]["provider"], "anthropic");
        assert_eq!(json[0]["id"], "gpt-4.1");
        assert_eq!(hub.list_models_filtered(true, Some("openai"), None).await.unwrap().len(), 3);
        assert_eq!(hub.list_models_filtered(false, Some("faux"), None).await.unwrap().len(), 1);
        let h = hub.create_session(&hub.config.clients[0], SessionRequest { provider: Some("anthropic".into()), model: Some("gpt-4.1".into()), ..Default::default() }).unwrap();
        assert_eq!(h.agent.config.provider.id(), "anthropic");
        assert_eq!(h.agent.config.reasoning.get(), Some(ThinkingLevel::High));
        assert_eq!(h.agent.config.api, agent_ai::Api::Auto);
        assert_eq!(hub.effective_api(&h.agent.config), "n/a");
        assert_eq!(h.scope().provider.as_deref(), Some("anthropic"));
        let mut events = h.subscribe();
        h.submit("hello".into(), None);
        let mut text = String::new();
        while let Ok(event) = events.recv().await {
            match event {
                AgentEvent::MessageEnd { message: Message::Assistant(a) } => text = a.text(),
                AgentEvent::AgentSettled { .. } => break,
                _ => {}
            }
        }
        assert_eq!(text, "echo: hello");
        assert_eq!(h.effective_effort(), None); // Non-OpenAI messages still record the actual thinking level.
        assert_eq!(h.effective_api(), None);
    }

    /// 记录每次请求的 provider（回复与 faux 相同）；可指定模型目录。
    pub(crate) struct RecordingProvider {
        pub id: &'static str,
        pub seen: Arc<Mutex<Vec<agent_ai::Request>>>,
        pub models: Vec<&'static str>,
    }
    impl Provider for RecordingProvider {
        fn id(&self) -> &str {
            self.id
        }
        fn stream(&self, req: agent_ai::Request, cancel: tokio_util::sync::CancellationToken) -> agent_ai::EventStream {
            self.seen.lock().unwrap().push(req.clone());
            FauxProvider.stream(req, cancel)
        }
        fn list_models(&self) -> futures::future::BoxFuture<'_, Result<Vec<ModelInfo>, String>> {
            let models = self.models.iter().map(|id| agent_ai::models::info_for(id.to_string(), Some("anthropic".into()), None)).collect();
            Box::pin(async move { Ok(models) })
        }
    }

    pub(crate) type Seen = Arc<Mutex<Vec<agent_ai::Request>>>;

    /// default profile 走 anthropic（记录请求的 faux 实现），issues 可查询。
    fn claude_hub(models: Vec<&'static str>, edit: impl FnOnce(&mut Profile)) -> (Arc<Hub>, Seen) {
        let mut hub = Hub::new(config(), "faux", None, None).unwrap();
        let inner = Arc::get_mut(&mut hub).unwrap();
        let seen = Seen::default();
        inner.providers.insert("anthropic".into(), Arc::new(RecordingProvider { id: "anthropic", seen: seen.clone(), models }));
        inner.issues = Reporter::new(&inner.config.alerts, None, vec![]);
        let profile = inner.config.profiles.get_mut("default").unwrap();
        profile.provider = Some("anthropic".into());
        edit(profile);
        (hub, seen)
    }

    async fn prompt_and_wait(h: &Arc<SessionHandle>, text: &str) {
        let mut rx = h.subscribe();
        h.submit(text.into(), None);
        settled(&mut rx).await;
    }

    fn is_router(req: &agent_ai::Request) -> bool {
        req.system_prompt.as_deref() == Some(crate::routing::ROUTER_SYSTEM_PROMPT)
    }

    #[tokio::test]
    async fn claude_default_model_and_overrides() {
        let (hub, _) = claude_hub(vec![], |_| {});
        let client = &hub.config.clients[0];
        let h = hub.create_session(client, SessionRequest::default()).unwrap();
        assert_eq!(h.model(), crate::config::DEFAULT_CLAUDE_MODEL);
        assert_eq!(h.model(), "claude-opus-5-6");
        assert_eq!(h.routing().deep_model.as_deref(), Some(crate::config::DEFAULT_CLAUDE_DEEP_MODEL));
        assert_eq!(h.routing().depth, Depth::Standard);
        let (mut hub, _) = claude_hub(vec![], |_| {});
        let inner = Arc::get_mut(&mut hub).unwrap();
        inner.config.providers.insert("anthropic".into(), crate::config::ProviderConfig { default_model: Some("claude-sonnet-5-5".into()), ..Default::default() });
        let client = hub.config.clients[0].clone();
        assert_eq!(hub.create_session(&client, SessionRequest::default()).unwrap().model(), "claude-sonnet-5-5");
        let (hub, _) = claude_hub(vec![], |p| p.model = Some("claude-haiku-5-5".into()));
        assert_eq!(hub.create_session(&hub.config.clients[0], SessionRequest::default()).unwrap().model(), "claude-haiku-5-5");
        // 非 anthropic profile 没有默认深度模型
        let hub = Hub::new(config(), "faux", None, None).unwrap();
        assert_eq!(hub.create_session(&hub.config.clients[0], SessionRequest::default()).unwrap().routing().deep_model, None);
    }

    #[tokio::test]
    async fn explicit_model_wins_and_static_depths() {
        let (hub, seen) = claude_hub(vec![], |p| {
            p.model = Some("claude-sonnet-4-6".into());
            p.reasoning_effort = Some(ThinkingLevel::Medium);
        });
        let client = &hub.config.clients[0];
        let explicit = hub.create_session(client, SessionRequest { model: Some("claude-opus-4-6".into()), depth: Some(Depth::Deep), ..Default::default() }).unwrap();
        prompt_and_wait(&explicit, "hello").await;
        let routing = explicit.routing();
        assert_eq!((routing.model.as_str(), routing.reason.as_str(), routing.depth, routing.decided), ("claude-opus-4-6", "explicit model", Depth::Deep, true));
        assert_eq!(seen.lock().unwrap().last().unwrap().model, "claude-opus-4-6");

        let deep = hub.create_session(client, SessionRequest { depth: Some(Depth::Deep), ..Default::default() }).unwrap();
        // 固定 id 的深度模型在创建时就生效；effort medium 在 fable 上被钳制到 high
        assert_eq!(deep.model(), "claude-fable-5-1");
        assert_eq!(deep.effective_effort(), Some(ThinkingLevel::High));
        assert_eq!(deep.effort_fields()["effortAdjusted"], "clamped to allowed top-three levels");
        prompt_and_wait(&deep, "hello").await;
        let last = seen.lock().unwrap().last().unwrap().clone();
        assert_eq!((last.model.as_str(), last.reasoning), ("claude-fable-5-1", Some(ThinkingLevel::High)));
        assert_eq!(deep.routing().base_model, "claude-sonnet-4-6");
        assert_eq!(deep.routing().reason, "depth deep");

        let standard = hub.create_session(client, SessionRequest::default()).unwrap();
        assert_eq!(standard.effective_effort(), Some(ThinkingLevel::Medium));
        assert!(standard.effort_fields()["effortAdjusted"].is_null());
        // 第一次 prompt 之前可以改 depth
        standard.set_depth(Depth::Deep).unwrap();
        assert_eq!(standard.model(), "claude-fable-5-1");
        standard.set_depth(Depth::Standard).unwrap();
        prompt_and_wait(&standard, "hello").await;
        assert_eq!(seen.lock().unwrap().last().unwrap().model, "claude-sonnet-4-6");
        assert!(standard.set_depth(Depth::Deep).unwrap_err().is::<DepthLocked>());
        assert!(!seen.lock().unwrap().iter().any(is_router));
    }

    #[tokio::test]
    async fn auto_routing_uses_router_once() {
        for (prompt, expected_model, reason) in
            [(r#"{"deep":true,"reason":"open-ended design"}"#, "claude-fable-5-1", "router: open-ended design"), (r#"{"deep":false,"reason":"small edit"}"#, "claude-sonnet-4-6", "router: small edit")]
        {
            let (hub, seen) = claude_hub(vec![], |p| {
                p.model = Some("claude-sonnet-4-6".into());
                p.auto_route = true;
                p.router_model = Some("claude-haiku-4-5".into());
            });
            let h = hub.create_session(&hub.config.clients[0], SessionRequest::default()).unwrap();
            assert_eq!(h.routing().depth, Depth::Auto);
            assert!(!h.routing().decided);
            let mut rx = h.subscribe();
            prompt_and_wait(&h, prompt).await;
            let mut routed = None;
            while let Ok(event) = rx.try_recv() {
                if let AgentEvent::ModelRouted { routing } = event {
                    routed = Some(routing);
                }
            }
            assert_eq!(routed.unwrap()["model"], expected_model);
            let routing = h.routing();
            assert_eq!((routing.model.as_str(), routing.reason.as_str(), routing.auto), (expected_model, reason, true));
            assert!(routing.usage.is_some());
            {
                let seen = seen.lock().unwrap();
                assert_eq!(seen.len(), 2);
                assert!(is_router(&seen[0]));
                assert_eq!((seen[0].model.as_str(), seen[0].max_tokens, seen[0].tools.len()), ("claude-haiku-4-5", Some(crate::routing::ROUTER_MAX_TOKENS), 0));
                assert_eq!(seen[0].reasoning, Some(ThinkingLevel::Low));
                assert_eq!(seen[1].model, expected_model);
            }
            // 第二次 prompt 不再路由
            prompt_and_wait(&h, r#"{"deep":true,"reason":"again"}"#).await;
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 3);
            assert!(!is_router(&seen[2]));
            assert_eq!(seen[2].model, expected_model);
            assert_eq!(h.routing().reason, reason);
        }
    }

    #[tokio::test]
    async fn router_garbage_falls_back_to_standard_and_reports_issue() {
        let (hub, seen) = claude_hub(vec![], |p| {
            p.model = Some("claude-sonnet-4-6".into());
            p.auto_route = true;
        });
        let h = hub.create_session(&hub.config.clients[0], SessionRequest::default()).unwrap();
        prompt_and_wait(&h, "hello there").await;
        let routing = h.routing();
        assert_eq!(routing.model, "claude-sonnet-4-6");
        assert!(routing.reason.starts_with("router error: "), "{}", routing.reason);
        assert_eq!(seen.lock().unwrap()[0].model, "claude-sonnet-4-6"); // routerModel defaults to the base model
        hub.issues.flush(Duration::from_secs(2)).await;
        let issues = hub.issues.recent(Some("default"), 0, 100);
        let issue = issues.iter().find(|e| e.kind == "routing_error").expect("routing issue");
        assert_eq!(issue.severity, Severity::Warn);
        assert_eq!(issue.scope.session_id.as_deref(), Some(h.id.as_str()));
        assert!(!serde_json::to_string(issue).unwrap().contains("hello there"));
    }

    #[tokio::test]
    async fn latest_alias_resolves_from_catalog_at_first_prompt() {
        let catalog = vec!["claude-fable-5", "claude-fable-5-20260101", "claude-fable-5-1", "claude-opus-5-5"];
        let (hub, seen) = claude_hub(catalog, |p| p.deep_model = Some("latest:claude-fable".into()));
        let h = hub.create_session(&hub.config.clients[0], SessionRequest { depth: Some(Depth::Deep), ..Default::default() }).unwrap();
        assert_eq!(h.model(), "claude-opus-5-6");
        assert_eq!(h.routing().deep_model.as_deref(), Some("latest:claude-fable"));
        prompt_and_wait(&h, "hello").await;
        assert_eq!(h.routing().model, "claude-fable-5-1");
        assert_eq!(h.routing().deep_model.as_deref(), Some("claude-fable-5-1"));
        assert_eq!(seen.lock().unwrap().last().unwrap().model, "claude-fable-5-1");

        let (hub, _) = claude_hub(vec!["claude-opus-5-5"], |p| p.deep_model = Some("latest:claude-fable".into()));
        let h = hub.create_session(&hub.config.clients[0], SessionRequest { depth: Some(Depth::Deep), ..Default::default() }).unwrap();
        prompt_and_wait(&h, "hello").await;
        assert_eq!(h.routing().model, "claude-opus-5-6");
        assert!(h.routing().reason.contains("no model matches latest:claude-fable"), "{}", h.routing().reason);
    }

    /// 捕获 WARN 事件消息与 session_run span 上重录的字段。
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<String>>>);

    struct FieldText<'a>(&'a str, Option<String>);
    impl tracing::field::Visit for FieldText<'_> {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == self.0 {
                self.1 = Some(value.to_string());
            }
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == self.0 {
                self.1 = Some(format!("{value:?}"));
            }
        }
    }

    impl<S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>> tracing_subscriber::Layer<S> for Capture {
        fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            if *event.metadata().level() == tracing::Level::WARN {
                let mut v = FieldText("message", None);
                event.record(&mut v);
                self.0.lock().unwrap().push(format!("warn:{}", v.1.unwrap_or_default()));
            }
        }
        fn on_record(&self, id: &tracing::span::Id, values: &tracing::span::Record<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
            if ctx.span(id).is_some_and(|s| s.name() == "session_run") {
                for name in ["model", "reasoning_effort"] {
                    let mut v = FieldText(name, None);
                    values.record(&mut v);
                    if let Some(value) = v.1 {
                        self.0.lock().unwrap().push(format!("{name}:{value}"));
                    }
                }
            }
        }
    }

    fn capture() -> (Capture, tracing::subscriber::DefaultGuard) {
        use tracing_subscriber::layer::SubscriberExt;
        let capture = Capture::default();
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
        (capture, guard)
    }

    /// 同 [`capture_all`]，并把 WARN/ERROR 日志按生产 IssuesLayer 的规则转发到 `reporter`（用于检查 log_warn 重复上报）。
    fn capture_with_issues(reporter: &Arc<Reporter>) -> (AllFields, tracing::subscriber::DefaultGuard) {
        use tracing_subscriber::layer::SubscriberExt;
        let capture = AllFields::default();
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()).with(crate::logging::IssuesTo(reporter.clone())));
        (capture, guard)
    }

    #[tokio::test]
    async fn session_run_span_records_routed_model() {
        let catalog = vec!["claude-opus-5-5", "claude-fable-5-1"];
        let (hub, _) = claude_hub(catalog, |p| p.deep_model = Some("latest:claude-fable".into()));
        let (capture, _guard) = capture();
        let h = hub.create_session(&hub.config.clients[0], SessionRequest { depth: Some(Depth::Deep), reasoning_effort: Some(ThinkingLevel::High), ..Default::default() }).unwrap();
        assert_eq!(h.model(), "claude-opus-5-6");
        prompt_and_wait(&h, "hello").await;
        assert_eq!(h.routing().model, "claude-fable-5-1");
        let seen = capture.0.lock().unwrap().clone();
        assert!(seen.contains(&"model:claude-fable-5-1".to_string()), "{seen:?}");
        assert!(seen.iter().any(|s| s.starts_with("reasoning_effort:")), "{seen:?}");
    }

    /// text 格式下 `span.record` 是追加的：session_run span 上每个字段只能出现一次（首次路由与后续 run 都一样）。
    #[tokio::test]
    async fn session_run_span_fields_not_duplicated_in_text_logs() {
        use tracing_subscriber::layer::SubscriberExt;
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let writer = buf.clone();
        let layer = tracing_subscriber::fmt::layer().with_ansi(false).with_writer(move || writer.clone());
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
        let (hub, _) = claude_hub(vec![], |p| p.model = Some("claude-sonnet-4-6".into()));
        let h = hub.create_session(&hub.config.clients[0], SessionRequest { reasoning_effort: Some(ThinkingLevel::Low), ..Default::default() }).unwrap();
        prompt_and_wait(&h, "hello").await;
        prompt_and_wait(&h, "again").await;
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text.lines().filter(|l| l.contains("run finished")).collect();
        assert_eq!(lines.len(), 2, "{text}");
        for line in lines {
            assert_eq!(line.matches(" reasoning_effort=").count(), 1, "{line}");
            assert_eq!(line.matches(" model=").count(), 1, "{line}");
            assert!(line.contains("requested_reasoning_effort=\"low\"") && line.contains(" reasoning_effort=\"medium\""), "{line}");
        }
    }

    #[tokio::test]
    async fn effort_adjustment_warns_once_per_session_model() {
        let (hub, _) = claude_hub(vec![], |p| p.model = Some("claude-sonnet-4-6".into()));
        let (capture, _guard) = capture();
        let warns = || capture.0.lock().unwrap().iter().filter(|s| *s == "warn:reasoning effort adjusted").count();
        // 创建时解析一次，第一次 prompt 路由时再次解析同一 (模型, 请求值)：只 warn 一次。
        let h = hub.create_session(&hub.config.clients[0], SessionRequest { reasoning_effort: Some(ThinkingLevel::Xhigh), ..Default::default() }).unwrap();
        prompt_and_wait(&h, "hello").await;
        prompt_and_wait(&h, "again").await;
        assert_eq!(warns(), 1);
        // 请求值变化后的新调整再 warn 一次；不需要调整时不 warn。
        h.set_reasoning_effort(Some(ThinkingLevel::Low));
        h.set_reasoning_effort(Some(ThinkingLevel::High));
        assert_eq!(warns(), 2);
    }

    #[tokio::test]
    async fn effort_changes_apply_to_next_call_and_clamp() {
        let (hub, seen) = claude_hub(vec![], |p| p.model = Some("claude-sonnet-4-6".into()));
        let h = hub.create_session(&hub.config.clients[0], SessionRequest { reasoning_effort: Some(ThinkingLevel::High), ..Default::default() }).unwrap();
        let mut rx = h.subscribe();
        let change = h.set_reasoning_effort(Some(ThinkingLevel::Low));
        assert_eq!(
            change,
            EffortChange {
                requested: Some(ThinkingLevel::Low),
                effective: Some(ThinkingLevel::Medium),
                adjusted: Some("clamped to allowed top-three levels".into()),
                allowed: vec![ThinkingLevel::Medium, ThinkingLevel::High, ThinkingLevel::Max]
            }
        );
        match rx.try_recv().unwrap() {
            AgentEvent::EffortChanged { requested, effective, adjusted } => {
                assert_eq!((requested, effective), (Some(ThinkingLevel::Low), Some(ThinkingLevel::Medium)));
                assert!(adjusted.is_some());
            }
            other => panic!("unexpected {other:?}"),
        }
        prompt_and_wait(&h, "hello").await;
        assert_eq!(seen.lock().unwrap().last().unwrap().reasoning, Some(ThinkingLevel::Medium));
        h.set_reasoning_effort(Some(ThinkingLevel::Max));
        prompt_and_wait(&h, "hello").await;
        assert_eq!(seen.lock().unwrap().last().unwrap().reasoning, Some(ThinkingLevel::Max));
        assert_eq!(h.requested_effort(), Some(ThinkingLevel::Max));
    }

    /// gpt-6.3-astra：没有显式 effort 时用 xhigh，优先于 profile / 全局默认；显式 effort 仍然生效；其它模型不受影响。
    #[test]
    fn gpt_6_3_astra_uses_xhigh_unless_effort_is_explicit() {
        let mut hub = Hub::new(config(), "faux", None, None).unwrap();
        let inner = Arc::get_mut(&mut hub).unwrap();
        inner.providers.insert("openai".into(), Arc::new(RecordingProvider { id: "openai", seen: Seen::default(), models: vec![] }));
        inner.config.default_reasoning_effort = Some(ThinkingLevel::High);
        let profile = inner.config.profiles.get_mut("default").unwrap();
        profile.provider = Some("openai".into());
        profile.model = Some("gpt-6.1-sol".into());
        profile.reasoning_effort = Some(ThinkingLevel::High);
        profile.allowed_models = None;
        let client = hub.config.clients[0].clone();
        let effort = |model: Option<&str>, requested: Option<ThinkingLevel>| {
            let h = hub.create_session(&client, SessionRequest { model: model.map(str::to_string), reasoning_effort: requested, ..Default::default() }).unwrap();
            let f = h.effort_fields();
            (h.model(), f["reasoningEffort"].clone(), f["requestedReasoningEffort"].clone())
        };
        let xhigh = serde_json::json!("xhigh");
        let high = serde_json::json!("high");
        assert_eq!(effort(Some("gpt-6.3-astra"), None), ("gpt-6.3-astra".to_string(), xhigh.clone(), xhigh.clone()));
        assert_eq!(effort(Some("gpt-6.3-astra"), Some(ThinkingLevel::Max)).1, serde_json::json!("max"));
        assert_eq!(effort(Some("gpt-6.3-astra"), Some(ThinkingLevel::High)).1, high.clone());
        assert_eq!(effort(Some("gpt-6.2-astra"), None).1, high.clone());
        assert_eq!(effort(None, None), ("gpt-6.1-sol".to_string(), high.clone(), high.clone()));
        // profile 默认模型就是 gpt-6.3-astra 时同样用 xhigh。
        let _ = effort;
        Arc::get_mut(&mut hub).unwrap().config.profiles.get_mut("default").unwrap().model = Some("gpt-6.3-astra".into());
        let h = hub.create_session(&client, SessionRequest::default()).unwrap();
        assert_eq!((h.model(), h.effort_fields()["reasoningEffort"].clone()), ("gpt-6.3-astra".to_string(), xhigh));
    }

    #[tokio::test]
    async fn memory_hub_leaves_server_journals_untouched_with_or_without_server() {
        let cfg = config();
        let dir = cfg.data_dir();
        let server = Hub::with_reporter(cfg.clone(), "faux", None, None, Reporter::noop(), StoreMode::Persistent).unwrap();
        let task: Task = serde_json::from_value(serde_json::json!({
            "taskId": "server-task", "owner": "default", "sessionId": "server-session", "status": "running", "createdAt": unix_ms(),
            "finishedAt": null, "result": null, "error": null, "delivery": null, "deliveries": []
        }))
        .unwrap();
        server.store.save_task(&task).unwrap();
        server.store.tasks.lock().unwrap().insert(task.task_id.clone(), task.clone());
        let delivery = crate::store::Delivery {
            url: "http://127.0.0.1:1/hook".into(),
            payload: serde_json::json!({"ok": true}),
            client: Some("default".into()),
            session_id: None,
            task_id: None,
            index: None,
            status: DeliveryStatus { delivery_id: "server-delivery".into(), event: "task.completed".into(), state: DeliveryState::Pending, attempts: 1, last_status: Some(500), last_error: None },
        };
        server.store.save_delivery(&delivery).unwrap();
        let snapshot = || {
            let mut files: Vec<_> = std::fs::read_dir(dir.join("state")).unwrap().map(|entry| entry.unwrap().path()).collect();
            files.sort();
            files.into_iter().map(|path| (path.file_name().unwrap().to_owned(), std::fs::read(path).unwrap())).collect::<Vec<_>>()
        };
        let before = snapshot();
        let mut server = Some(server);
        for running in [true, false] {
            if !running {
                drop(server.take());
            }
            let memory = Hub::new(cfg.clone(), "faux", None, None).unwrap();
            assert!(memory.store.tasks.lock().unwrap().is_empty());
            assert!(memory.store.pending().is_empty());
            let h = memory.create_session(&cfg.clients[0], SessionRequest::default()).unwrap();
            let (local, _) = memory.submit_task(&cfg.clients[0], &h.id, "hello".into(), &[]).unwrap();
            memory.finish_task(&local.task_id, TaskStatus::Succeeded, serde_json::json!({"text": "done"})).unwrap();
            memory.store.save_delivery(&delivery).unwrap();
            assert_eq!(memory.store.pending().len(), 1);
            let mut completed = delivery.clone();
            completed.status.state = DeliveryState::Delivered;
            memory.store.save_delivery(&completed).unwrap();
            assert!(memory.store.pending().is_empty());
            memory.abort_all().await;
            drop(memory);
            assert_eq!(snapshot(), before);
        }
        // With no existing state, standalone commands must not even create the data directory.
        let mut fresh = cfg;
        fresh.data_dir = Some(dir.join("unused"));
        let memory = Hub::new(fresh.clone(), "faux", None, None).unwrap();
        assert!(!fresh.data_dir().exists());
        drop(memory);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn restart_resumes_same_delivery_and_interrupts_running_task() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        let healthy = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let app = Router::new().route(
            "/hook",
            post({
                let healthy = healthy.clone();
                let seen = seen.clone();
                move |Json(payload): Json<serde_json::Value>| {
                    let healthy = healthy.clone();
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push(payload);
                        if healthy.load(Ordering::Relaxed) {
                            StatusCode::NO_CONTENT
                        } else {
                            StatusCode::INTERNAL_SERVER_ERROR
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = WebhookTarget { url: format!("http://{}/hook", listener.local_addr().unwrap()), secret: Some("PRIVATE-WEBHOOK-KEY".into()) };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = std::env::temp_dir().join(format!("sub-bot-resume-{}", uuid::Uuid::new_v4()));
        let mut cfg = config();
        cfg.data_dir = Some(dir.clone());
        cfg.clients[0].resolved_webhooks = vec![ResolvedTarget { target: target.clone(), events: None, min_severity: None }];
        let reporter = Reporter::new(&cfg.alerts, None, vec![]);
        let hub = Hub::with_reporter(cfg.clone(), "faux", None, None, reporter.clone(), StoreMode::Persistent).unwrap();
        let h = hub.create_session(&cfg.clients[0], SessionRequest::default()).unwrap();
        let (task, _) = hub.submit_task(&cfg.clients[0], &h.id, "hello".into(), &cfg.clients[0].resolved_webhooks).unwrap();
        let queue = hub.webhook_queue(task.task_id.clone(), target);
        queue.send(("task.completed", serde_json::json!({"ok": true}))).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while hub.store.pending().iter().all(|d| d.status.last_status != Some(500)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let delivery_id = hub.store.pending()[0].status.delivery_id.clone();
        let weak = Arc::downgrade(&hub.store);
        drop(queue);
        drop(hub);
        assert!(weak.upgrade().is_none());
        healthy.store(true, Ordering::Relaxed);
        let hub = reopen(|| Hub::with_reporter(cfg.clone(), "faux", None, None, reporter.clone(), StoreMode::Persistent));
        let restored = hub.get_task(&cfg.clients[0], &task.task_id).unwrap();
        assert_eq!(restored.status, TaskStatus::Failed);
        assert_eq!(restored.error.as_deref(), Some("interrupted by restart"));
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if hub.get_task(&cfg.clients[0], &task.task_id).unwrap().delivery.is_some_and(|d| d.state == DeliveryState::Delivered) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        reporter.flush(Duration::from_secs(3)).await;
        hub.store.flush().await;
        let restored = hub.get_task(&cfg.clients[0], &task.task_id).unwrap();
        let delivered = restored.delivery.unwrap();
        assert_eq!(delivered.delivery_id, delivery_id);
        assert_eq!(delivered.attempts, 2);
        assert!(reporter.recent(Some("default"), 0, 100).iter().any(|e| e.kind == "task_interrupted" && e.scope.task_id.as_deref() == Some(&task.task_id)));
        let payloads = seen.lock().unwrap().clone();
        let completed: Vec<_> = payloads.iter().filter(|p| p["event"] == "task.completed").collect();
        assert_eq!(completed.len(), 2);
        assert!(completed.iter().all(|p| p["deliveryId"] == delivery_id));
        for name in ["tasks.jsonl", "deliveries.jsonl"] {
            assert!(!std::fs::read_to_string(dir.join("state").join(name)).unwrap().contains("PRIVATE-WEBHOOK-KEY"));
        }
        drop(hub);
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn removed_target_is_failed_and_shutdown_wait_is_bounded() {
        let dir = std::env::temp_dir().join(format!("sub-bot-removed-{}", uuid::Uuid::new_v4()));
        let mut cfg = config();
        cfg.data_dir = Some(dir.clone());
        cfg.shutdown_grace_secs = 0;
        let reporter = Reporter::new(&cfg.alerts, None, vec![]);
        let hub = Hub::with_reporter(cfg.clone(), "faux", None, None, reporter.clone(), StoreMode::Persistent).unwrap();
        let h = hub.create_session(&cfg.clients[0], SessionRequest::default()).unwrap();
        let (task, _) = hub.submit_task(&cfg.clients[0], &h.id, "hello".into(), &[]).unwrap();
        let queue = hub.webhook_queue(task.task_id.clone(), WebhookTarget { url: "http://127.0.0.1:1/removed".into(), secret: None });
        queue.send(("task.completed", serde_json::json!({}))).unwrap();
        tokio::time::timeout(Duration::from_secs(1), hub.abort_all()).await.unwrap();
        assert!(hub.is_shutting_down());
        assert!(!hub.store.pending().is_empty());
        drop(queue);
        drop(hub);
        let hub = reopen(|| Hub::with_reporter(cfg.clone(), "faux", None, None, reporter.clone(), StoreMode::Persistent));
        tokio::time::timeout(Duration::from_secs(3), hub.store.flush()).await.unwrap();
        reporter.flush(Duration::from_secs(3)).await;
        let task = hub.get_task(&cfg.clients[0], &task.task_id).unwrap();
        let delivery = task.delivery.unwrap();
        assert_eq!(delivery.state, DeliveryState::Failed);
        assert_eq!(delivery.last_error.as_deref(), Some("target no longer configured"));
        assert!(reporter.recent(Some("default"), 0, 100).iter().any(|e| e.kind == "webhook_target_removed"));
        drop(hub);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn sync_chat_routes_issues_and_late_summary_only_to_owner() {
        use tower::ServiceExt;
        let seen = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
        let app = axum::Router::new().route(
            "/{owner}",
            axum::routing::post({
                let seen = seen.clone();
                move |axum::extract::Path(owner): axum::extract::Path<String>, axum::Json(payload): axum::Json<serde_json::Value>| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push((owner, payload));
                        axum::http::StatusCode::NO_CONTENT
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut cfg = config();
        cfg.alerts.dedup_window_secs = 1;
        let target =
            |owner: &str, severity| ResolvedTarget { target: WebhookTarget { url: format!("{base}/{owner}"), secret: None }, events: Some(vec!["issues".into()]), min_severity: Some(severity) };
        cfg.clients[0].resolved_webhooks = vec![target("own", Severity::Warn), target("filtered", Severity::Fatal)];
        cfg.clients.push(Client { name: "other".into(), resolved_webhooks: vec![target("other", Severity::Warn)], ..cfg.clients[0].clone() });
        let reporter = Reporter::new(&cfg.alerts, None, vec![]);
        let hub = Hub::with_reporter(cfg.clone(), "faux", None, None, reporter.clone(), StoreMode::Memory).unwrap();
        let session = hub.create_session(&cfg.clients[0], SessionRequest::default()).unwrap();
        // 配置校验要求 maxTurns >= 1；直接把运行期上限设为 0，让第一次模型调用就达到上限
        session.agent.config.max_turns.set(0);
        let app = crate::http::test_router(hub.clone());
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat")
            .header("content-type", "application/json")
            .header("authorization", "Bearer test-token")
            .body(axum::body::Body::from(serde_json::json!({"message": "hello", "sessionId": session.id}).to_string()))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        tokio::time::timeout(Duration::from_secs(3), async {
            while reporter.recent(Some("default"), 0, 100).is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        session.report_issue(Severity::Warn, "max_turns", "runtime", "max_turns", serde_json::json!({}));
        tokio::time::sleep(Duration::from_millis(300)).await;
        reporter.unsubscribe(&crate::issues::ScopeKey::Session(session.id.clone()));
        // Exercise actual window expiration, not an explicit flush while the route is active.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if seen.lock().unwrap().iter().any(|(_, p)| p["data"]["count"].as_u64().is_some_and(|n| n > 1)) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let payloads = seen.lock().unwrap().clone();
        assert_eq!(payloads.len(), 2);
        assert!(payloads.iter().all(|(owner, p)| owner == "own" && p["data"]["client"] == "default"));
        hub.abort_all().await;
        server.abort();
    }

    #[test]
    fn llm_http_status_is_generic_and_not_taken_from_body_numbers() {
        for (text, expected) in [
            ("Anthropic HTTP 404 Not Found: model missing", ("llm_error", Some(404))),
            ("OpenAI HTTP 500 Internal Server Error", ("llm_error", Some(500))),
            ("Anthropic HTTP 529: overloaded", ("llm_error", Some(529))),
            ("OpenAI HTTP 401 Unauthorized", ("llm_auth", Some(401))),
            ("OpenAI HTTP 403 Forbidden", ("llm_auth", Some(403))),
            ("OpenAI HTTP 429 Too Many Requests", ("llm_rate_limit", Some(429))),
            ("OpenAI HTTP 400: input has 429 tokens", ("llm_error", Some(400))),
            ("model-401-403-429 not found", ("llm_error", None)),
            ("HTTP 4040", ("llm_error", None)),
            ("HTTP 40", ("llm_error", None)),
            ("HTTP 错误", ("llm_error", None)),
        ] {
            assert_eq!(classify_llm_error(text), expected, "{text}");
        }
    }

    #[tokio::test]
    async fn llm_issue_summaries_are_informative_redacted_and_bounded() {
        let mut hub = Hub::new(config(), "faux", None, None).unwrap();
        Arc::get_mut(&mut hub).unwrap().issues = Reporter::new(&hub.config.alerts, None, vec!["configured-private-value".into()]);
        let long_message = format!("{}configured-private-value {}", "界".repeat(290), "尾".repeat(50));
        for (error, expected, status) in [
            (
                r#"Anthropic HTTP 404 Not Found: {"type":"error","error":{"type":"not_found_error","message":"model: claude-nonexistent-xyz"},"request_id":"unused"}"#,
                "model: claude-nonexistent-xyz".to_owned(),
                Some(404),
            ),
            (
                r#"OpenAI HTTP 404 Not Found (responses API): {"error":{"message":"Unknown model; sk-private-key configured-private-value","type":"invalid_request_error"}}"#,
                "Unknown model; [redacted] [redacted]".to_owned(),
                Some(404),
            ),
            (r#"Anthropic stream error: {"type":"api_error","message":"provider unavailable"}"#, "provider unavailable".to_owned(), None),
            ("OpenAI HTTP 502: upstream unavailable sk-private-key", "OpenAI HTTP 502: upstream unavailable [redacted]".to_owned(), Some(502)),
            (long_message.as_str(), format!("{}[redacted]", "界".repeat(290)), None),
            ("", "LLM request failed".to_owned(), None),
        ] {
            let h = hub.create_session(&hub.config.clients[0], SessionRequest::default()).unwrap();
            h.report_event(&AgentEvent::MessageEnd { message: Message::Assistant(agent_ai::AssistantMessage::failed("test-model", agent_ai::StopReason::Error, error)) });
            hub.issues.flush(Duration::from_secs(2)).await;
            let events = hub.issues.recent(Some("default"), 0, 1);
            assert_eq!(events[0].kind, "llm_error");
            assert_eq!(events[0].message, expected);
            assert_eq!(events[0].details["status"], serde_json::json!(status));
            assert!(events[0].message.chars().count() <= 300);
        }
    }

    #[tokio::test]
    async fn llm_classification_and_safe_tool_issues() {
        for (text, expected) in [
            ("HTTP 401 secret", "llm_auth"),
            ("HTTP 403", "llm_auth"),
            ("invalid API key", "llm_auth"),
            ("HTTP 429", "llm_rate_limit"),
            ("context length exceeded", "llm_context_overflow"),
            ("stream idle timeout", "llm_stream_timeout"),
            ("Anthropic HTTP 401 Unauthorized: authentication failed", "llm_auth"),
            ("Anthropic HTTP 403 Forbidden: denied", "llm_auth"),
            (r#"Anthropic stream error: {"type":"authentication_error","message":"authentication failed"}"#, "llm_auth"),
            (r#"Anthropic stream error: {"type":"permission_error","message":"denied"}"#, "llm_auth"),
            (r#"Anthropic stream error: {"type":"rate_limit_error","message":"busy"}"#, "llm_rate_limit"),
            ("Anthropic HTTP 400 Bad Request: prompt is too long: 210000 tokens", "llm_context_overflow"),
            ("unknown", "llm_error"),
        ] {
            assert_eq!(classify_llm_error(text).0, expected);
        }
        let mut hub = Hub::new(config(), "faux", None, None).unwrap();
        Arc::get_mut(&mut hub).unwrap().issues = Reporter::new(&hub.config.alerts, None, vec![]);
        let h = hub.create_session(&hub.config.clients[0], SessionRequest::default()).unwrap();
        let hung_path = agent_core::blocking::BlockingError::TimedOut(Duration::from_secs(30)).to_string();
        for (text, kind) in [("[timed out] PRIVATE_OUTPUT", "tool_timeout"), (&hung_path, "tool_timeout"), ("[aborted] PRIVATE_OUTPUT", "tool_aborted"), ("PRIVATE_OUTPUT [exit code 7]", "tool_error")]
        {
            h.report_event(&AgentEvent::ToolExecutionEnd { tool_call_id: "call".into(), tool_name: "bash".into(), result: agent_core::ToolResult::error(text), is_error: true });
            hub.issues.flush(Duration::from_secs(2)).await;
            let events = hub.issues.recent(Some("default"), 0, 1);
            assert_eq!(events[0].kind, kind);
            assert!(!serde_json::to_string(&events).unwrap().contains("PRIVATE_OUTPUT"));
        }
        h.report_event(&AgentEvent::MessageRetry { attempt: 1, reason: "Anthropic HTTP 529: overloaded".into(), max_retries: 3, delay_ms: 1200, kind: "http_status".into(), discarded_tool_calls: 2 });
        hub.issues.flush(Duration::from_secs(2)).await;
        let events = hub.issues.recent(Some("default"), 0, 1);
        assert_eq!(events[0].kind, "llm_retry");
        assert_eq!(events[0].details["attempt"], 1);
        assert_eq!(events[0].details["maxRetries"], 3);
        assert_eq!(events[0].details["kind"], "http_status");
        assert_eq!(events[0].details["delayMs"], 1200);
        assert_eq!(events[0].details["discardedToolCalls"], 2);
        assert_eq!(events[0].scope.provider.as_deref(), Some("faux"));
        h.report_lag(42);
        hub.issues.flush(Duration::from_secs(2)).await;
        let events = hub.issues.recent(Some("default"), 0, 1);
        assert_eq!(events[0].kind, "events_lagged");
        assert_eq!(events[0].details["skipped"], 42);
    }

    #[tokio::test]
    async fn task_webhook_failure_keeps_issue_routes_after_task_cleanup() {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let seen = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let app = axum::Router::new()
            .route(
                "/failed",
                axum::routing::post({
                    let started = started.clone();
                    let release = release.clone();
                    move || {
                        let started = started.clone();
                        let release = release.clone();
                        async move {
                            started.notify_one();
                            release.notified().await;
                            axum::http::StatusCode::BAD_REQUEST
                        }
                    }
                }),
            )
            .route(
                "/issues",
                axum::routing::post({
                    let seen = seen.clone();
                    move |axum::Json(payload): axum::Json<serde_json::Value>| {
                        let seen = seen.clone();
                        async move {
                            seen.lock().unwrap().push(payload);
                            axum::http::StatusCode::NO_CONTENT
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut hub = Hub::new(config(), "faux", None, None).unwrap();
        Arc::get_mut(&mut hub).unwrap().issues = Reporter::new(&crate::config::AlertsConfig::default(), None, vec![]);
        let h = hub.create_session(&hub.config.clients[0], SessionRequest::default()).unwrap();
        let targets: Vec<_> = ["failed", "issues"]
            .into_iter()
            .map(|path| ResolvedTarget { target: WebhookTarget { url: format!("{base}/{path}"), secret: None }, events: Some(vec!["issues".into()]), min_severity: None })
            .collect();
        let (task, _) = hub.submit_task(&hub.config.clients[0], &h.id, "hello".into(), &targets).unwrap();
        let queue = hub.webhook_queue(task.task_id.clone(), targets[0].target.clone());
        queue.send(("task.completed", serde_json::json!({}))).unwrap();
        tokio::time::timeout(Duration::from_secs(3), started.notified()).await.unwrap();
        hub.unsubscribe_task(&task.task_id, &h);
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if !seen.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        hub.issues.flush(Duration::from_secs(3)).await;
        let payloads = seen.lock().unwrap().clone();
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["data"]["kind"], "webhook_delivery_failed");
        assert_eq!(payloads[0]["data"]["taskId"], task.task_id);
        assert_eq!(payloads[0]["data"]["sessionId"], h.id);
        assert_eq!(payloads[0]["data"]["client"], h.owner);
        drop(queue);
        hub.finish_task(&task.task_id, TaskStatus::Succeeded, serde_json::json!({}));
        hub.abort_all().await;
        server.abort();
    }

    #[tokio::test]
    async fn run_limits_emit_scoped_issues() {
        for kind in ["max_turns", "token_budget_exceeded", "run_timeout"] {
            let mut cfg = config();
            let profile = cfg.profiles.get_mut("default").unwrap();
            match kind {
                "max_turns" => {}
                "token_budget_exceeded" => profile.token_budget = Some(0),
                _ => profile.run_timeout_secs = Some(0),
            }
            let mut hub = Hub::new(cfg, "faux", None, None).unwrap();
            Arc::get_mut(&mut hub).unwrap().issues = Reporter::new(&hub.config.alerts, None, vec![]);
            let h = hub.create_session(&hub.config.clients[0], SessionRequest::default()).unwrap();
            if kind == "max_turns" {
                // 配置校验要求 maxTurns >= 1；直接把运行期上限设为 0
                h.agent.config.max_turns.set(0);
            }
            let mut rx = h.subscribe();
            h.submit("/tool bash {\"command\":\"sleep 10\"}".into(), None);
            settled(&mut rx).await;
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if hub.issues.recent(Some("default"), 0, 100).iter().any(|e| e.kind == kind && e.scope.session_id.as_deref() == Some(&h.id)) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            hub.abort_all().await;
        }
    }

    #[tokio::test]
    async fn hub_and_sessions_share_installed_reporter() {
        crate::issues::install(Reporter::noop());
        let reporter = crate::issues::global().unwrap();
        let hub = Hub::new(config(), "faux", None, None).unwrap();
        assert!(Arc::ptr_eq(&hub.issues, &reporter));
        let session = hub.create_session(&hub.config.clients[0], SessionRequest::default()).unwrap();
        assert!(Arc::ptr_eq(&session.issues, &reporter));
    }

    #[test]
    fn cap_is_typed_per_client_and_zero_is_unlimited() {
        let mut cfg = config();
        cfg.max_sessions_per_client = 1;
        let hub = Hub::new(cfg, "faux", None, None).unwrap();
        let client = &hub.config.clients[0];
        let h = hub.create_session(client, SessionRequest::default()).unwrap();
        let err = hub.create_session(client, SessionRequest::default()).err().unwrap();
        assert!(err.is::<TooManySessions>());
        let other = Client { name: "other".into(), ..client.clone() };
        hub.create_session(&other, SessionRequest::default()).unwrap();
        assert!(hub.remove(client, &h.id));
        hub.create_session(client, SessionRequest::default()).unwrap();

        let mut cfg = config();
        cfg.max_sessions_per_client = 0;
        let hub = Hub::new(cfg, "faux", None, None).unwrap();
        for _ in 0..65 {
            hub.create_session(&hub.config.clients[0], SessionRequest::default()).unwrap();
        }
    }

    #[test]
    fn cap_reclaims_only_owners_expired_sessions() {
        let mut cfg = config();
        cfg.max_sessions_per_client = 1;
        cfg.session_idle_ttl_secs = 10;
        let hub = Hub::new(cfg, "faux", None, None).unwrap();
        let client = &hub.config.clients[0];
        let other = Client { name: "other".into(), ..client.clone() };
        let h = hub.create_session(client, SessionRequest::default()).unwrap();
        let unrelated = hub.create_session(&other, SessionRequest::default()).unwrap();
        let past = Instant::now() - Duration::from_secs(11);
        *h.last_activity.lock().unwrap() = past;
        *unrelated.last_activity.lock().unwrap() = past;
        hub.create_session(client, SessionRequest::default()).unwrap();
        assert!(hub.get(client, &h.id).is_none());
        assert!(hub.get(&other, &unrelated.id).is_some());
    }

    #[test]
    fn idle_eviction_uses_fake_time_and_per_session_ttl() {
        let hub = Hub::new(config(), "faux", None, None).unwrap();
        let client = &hub.config.clients[0];
        let regular = hub.create_session(client, SessionRequest::default()).unwrap();
        let chat = hub.create_inner(client, SessionRequest::default(), true).unwrap();
        let now = Instant::now();
        *regular.last_activity.lock().unwrap() = now;
        *chat.last_activity.lock().unwrap() = now;
        assert_eq!(hub.evict_idle(now + Duration::from_secs(600)), 0);
        assert_eq!(hub.evict_idle(now + Duration::from_secs(601)), 1);
        assert!(hub.get(client, &chat.id).is_none());
        assert!(hub.get(client, &regular.id).is_some());
        assert_eq!(hub.evict_idle(now + Duration::from_secs(3601)), 1);
        assert_eq!(hub.evict_idle(now + Duration::from_secs(7200)), 0);
    }

    #[test]
    fn disabled_ttl_is_independent_of_chat_ttl() {
        let mut cfg = config();
        cfg.session_idle_ttl_secs = 0;
        cfg.chat_session_ttl_secs = 2;
        let hub = Hub::new(cfg.clone(), "faux", None, None).unwrap();
        let client = &hub.config.clients[0];
        let regular = hub.create_session(client, SessionRequest::default()).unwrap();
        hub.create_inner(client, SessionRequest::default(), true).unwrap();
        assert_eq!(hub.sweep_interval(), Some(Duration::from_secs(2)));
        assert_eq!(hub.evict_idle(Instant::now() + Duration::from_secs(7200)), 1);
        assert!(hub.get(client, &regular.id).is_some());
        drop(hub);
        cfg.chat_session_ttl_secs = 0;
        let hub = Hub::new(cfg, "faux", None, None).unwrap();
        assert_eq!(hub.sweep_interval(), Some(Duration::from_secs(60)));
        hub.create_inner(&hub.config.clients[0], SessionRequest::default(), true).unwrap();
        assert_eq!(hub.evict_idle(Instant::now() + Duration::from_secs(7200)), 0);
    }

    async fn settled(rx: &mut tokio::sync::broadcast::Receiver<AgentEvent>) -> bool {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let AgentEvent::AgentSettled { aborted } = rx.recv().await.unwrap() {
                    return aborted;
                }
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn abort_all_settles_persists_and_prevents_new_runs() {
        let dir = std::env::temp_dir().join(format!("sub-bot-shutdown-{}", uuid::Uuid::new_v4()));
        let hub = Hub::new(config(), "faux", Some(dir.clone()), None).unwrap();
        let client = &hub.config.clients[0];
        let mut handles = vec![];
        for _ in 0..2 {
            let h = hub.create_session(client, SessionRequest::default()).unwrap();
            let rx = h.subscribe();
            h.submit("hello".into(), None);
            h.submit("discard this queued message".into(), None);
            handles.push((h, rx));
        }
        tokio::time::timeout(Duration::from_secs(5), hub.abort_all()).await.unwrap();
        for (h, mut rx) in handles {
            assert!(settled(&mut rx).await);
            assert!(!h.agent.is_running());
            let path = h.hooks.path().unwrap();
            let persisted = Session::open(&path).unwrap().active_messages();
            assert!(!persisted.is_empty());
            assert_eq!(persisted, h.agent.messages().await);
            assert!(!persisted.contains(&Message::user_text("discard this queued message")));
            assert!(hub.submit(client, &h.id, "late".into(), None).is_none());
            assert!(h.pause().is_none(), "a compaction could start after the shutdown");
        }
        assert!(hub.create_session(client, SessionRequest::default()).err().unwrap().to_string().contains("shutting down"));
        hub.abort_all().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn remove_checks_owner_and_aborts_running_session() {
        let hub = Hub::new(config(), "faux", None, None).unwrap();
        let client = &hub.config.clients[0];
        let h = hub.create_session(client, SessionRequest::default()).unwrap();
        let other = Client { name: "other".into(), ..client.clone() };
        let mut rx = h.subscribe();
        h.submit("hello".into(), None);
        assert!(h.agent.is_running());
        assert!(!hub.remove(&other, &h.id));
        assert!(hub.get(&other, &h.id).is_none());
        assert!(hub.remove(client, &h.id));
        assert!(hub.get(client, &h.id).is_none());
        assert!(!hub.remove(client, &h.id));
        assert!(hub.submit(client, &h.id, "late".into(), None).is_none());
        assert!(settled(&mut rx).await);
        assert!(!h.agent.is_running());
        assert!(h.pause().is_none(), "a compaction could start after the deletion");
    }

    #[tokio::test]
    async fn running_sessions_survive_and_activity_refreshes_on_submit_and_settle() {
        let mut cfg = config();
        cfg.session_idle_ttl_secs = 10;
        let hub = Hub::new(cfg, "faux", None, None).unwrap();
        let client = &hub.config.clients[0];
        let h = hub.create_session(client, SessionRequest::default()).unwrap();
        let old = Instant::now() - Duration::from_secs(20);
        *h.last_activity.lock().unwrap() = old;
        let mut rx = h.subscribe();
        h.submit("hello".into(), None);
        assert!(*h.last_activity.lock().unwrap() > old);
        assert_eq!(hub.evict_idle(Instant::now() + Duration::from_secs(100)), 0);
        // 模拟长运行，settle 应重新开启完整的空闲窗口。
        *h.last_activity.lock().unwrap() = old;
        assert!(!settled(&mut rx).await);
        let finished = *h.last_activity.lock().unwrap();
        assert!(finished > old);
        assert_eq!(hub.evict_idle(finished + Duration::from_secs(10)), 0);
        assert_eq!(hub.evict_idle(finished + Duration::from_secs(11)), 1);
    }

    /// 记录所有 span 创建字段与事件字段（含 INFO），用于检查日志里有账号名、没有 key。
    #[derive(Clone, Default)]
    pub(crate) struct AllFields(pub(crate) Arc<Mutex<Vec<String>>>);

    struct Collect(String);
    impl tracing::field::Visit for Collect {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.push_str(&format!(" {}={value}", field.name()));
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push_str(&format!(" {}={value:?}", field.name()));
        }
    }

    impl<S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>> tracing_subscriber::Layer<S> for AllFields {
        fn on_new_span(&self, attrs: &tracing::span::Attributes<'_>, _: &tracing::span::Id, _: tracing_subscriber::layer::Context<'_, S>) {
            let mut c = Collect(format!("span:{}", attrs.metadata().name()));
            attrs.record(&mut c);
            self.0.lock().unwrap().push(c.0);
        }
        fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            let mut c = Collect("event:".into());
            event.record(&mut c);
            self.0.lock().unwrap().push(c.0);
        }
    }

    pub(crate) fn capture_all() -> (AllFields, tracing::subscriber::DefaultGuard) {
        use tracing_subscriber::layer::SubscriberExt;
        // Keep a second dispatcher alive while capturing. With only one registered dispatcher,
        // a parallel test with no thread-local subscriber can cache `never` for a new callsite.
        static KEEPALIVE: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
        KEEPALIVE.get_or_init(|| tracing::Dispatch::new(tracing_subscriber::registry()));
        let capture = AllFields::default();
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
        (capture, guard)
    }

    #[tokio::test]
    async fn cwd_external_context_and_tools_are_session_local() {
        use crate::sessions_tests::{hub, prompt, TempDir};
        use std::fs;
        let dir = TempDir::new();
        let workspace = dir.0.join("workspace");
        let inside = workspace.join("sub");
        let extra = dir.0.join("extra");
        let outside = extra.join("job");
        for (path, instructions, marker) in [
            (&workspace, "workspace instruction", "wrong: using sessionRoot"),
            (&inside, "inside instruction", "inside marker"),
            (&extra, "extra-parent instruction", "wrong: using allow-list root"),
            (&outside, "outside instruction", "outside marker"),
        ] {
            fs::create_dir_all(path).unwrap();
            fs::write(path.join("AGENTS.md"), instructions).unwrap();
            fs::write(path.join("marker"), marker).unwrap();
        }
        let (hub, _) = hub(&dir, |cfg| {
            let p = cfg.profiles.get_mut("default").unwrap();
            p.workspace_roots = vec![workspace.clone()];
            p.allowed_workspace_roots = vec![extra];
            p.load_context_files = true;
            let mut disabled = p.clone();
            disabled.load_context_files = false;
            cfg.profiles.insert("disabled".into(), disabled);
            cfg.clients[0].profiles.push("disabled".into());
        });
        let client = &hub.config.clients[0];
        let open = |path: &Path, profile| hub.create_session(client, SessionRequest { cwd: Some(path.into()), profile, ..Default::default() }).unwrap();
        let a = open(&inside, None);
        let b = open(&outside, None);
        assert_eq!(a.session_root, fs::canonicalize(workspace).unwrap());
        assert_eq!(b.session_root, fs::canonicalize(&outside).unwrap());
        let system_a = a.agent.config.system_prompt.as_deref().unwrap();
        let system_b = b.agent.config.system_prompt.as_deref().unwrap();
        assert!(system_a.find("workspace instruction").unwrap() < system_a.find("inside instruction").unwrap());
        assert!(!system_a.contains("outside instruction"));
        assert!(system_b.contains("outside instruction"));
        assert!(!system_b.contains("extra-parent instruction"));
        assert!(!system_b.contains("inside instruction"));
        let disabled = open(&outside, Some("disabled".into()));
        assert!(!disabled.agent.config.system_prompt.as_deref().unwrap().contains("instruction"));
        let read = r#"/tool read {"path":"marker"}"#;
        tokio::join!(prompt(&a, read), prompt(&b, read));
        for (h, marker) in [(a, "inside marker"), (b, "outside marker")] {
            let messages = h.agent.messages().await;
            let Some(Message::Assistant(m)) = messages.last() else { panic!("no assistant result") };
            assert_eq!(m.text(), format!("tool read returned: {marker}"));
        }
    }

    #[tokio::test]
    async fn cwd_decision_log_redacts_paths() {
        use crate::sessions_tests::{hub, TempDir};
        use std::fs;
        let dir = TempDir::new();
        let secret = "dummy-secret-in-directory";
        let root = dir.0.join(format!("{secret}\nline"));
        let cwd = root.join("sub");
        fs::create_dir_all(&cwd).unwrap();
        let denied = dir.0.join("unlogged-rejected-path");
        fs::create_dir(&denied).unwrap();
        let (hub, _) = hub(&dir, |cfg| {
            let p = cfg.profiles.get_mut("default").unwrap();
            p.workspace_roots = vec![root];
            p.allowed_workspace_roots.clear();
        });
        hub.issues.add_secret(secret.into());
        let (logs, _guard) = capture_all();
        let client = &hub.config.clients[0];
        let h = hub.create_session(client, SessionRequest { cwd: Some(cwd.clone()), system_prompt: Some("unlogged-custom-prompt".into()), ..Default::default() }).unwrap();
        assert_eq!(h.cwd, fs::canonicalize(cwd).unwrap());
        assert!(hub.remove(client, &h.id));
        // Even a restored session without any messages must be logged as restored.
        assert!(hub.load_persisted(client, &h.id).unwrap().is_some());
        assert!(hub.create_session(client, SessionRequest { cwd: Some(denied), ..Default::default() }).err().unwrap().is::<CwdError>());
        let logs = logs.0.lock().unwrap().join("\n");
        assert!(logs.contains("cwd_policy=list cwd_decision=workspace_root"), "{logs}");
        assert!(logs.contains("session_root=") && logs.contains(r"[redacted]\nline"), "{logs}");
        assert!(logs.contains("restored=true") && logs.contains("restored=false"), "{logs}");
        assert!(logs.contains("cwd_policy=list cwd_decision=denied"), "{logs}");
        for omitted in [secret, "unlogged-rejected-path", "unlogged-custom-prompt"] {
            assert!(!logs.contains(omitted), "{logs}");
        }
    }

    fn account(fields: serde_json::Value) -> crate::config::AccountConfig {
        serde_json::from_value(fields).unwrap()
    }

    fn openai_accounts(accounts: &[(&str, serde_json::Value)]) -> crate::config::ProviderConfig {
        crate::config::ProviderConfig { accounts: accounts.iter().map(|(n, v)| (n.to_string(), account(v.clone()))).collect(), ..Default::default() }
    }

    #[tokio::test]
    async fn loads_all_declared_accounts_with_required_and_optional_rules() {
        let mut cfg = config();
        cfg.providers.insert(
            "openai".into(),
            openai_accounts(&[
                ("work", serde_json::json!({"apiKeyEnv": "TEST_OPENAI_KEY_WORK", "organization": "org_1"})),
                ("proxy", serde_json::json!({"apiKeyEnv": "TEST_OPENAI_KEY_PROXY", "baseUrl": "http://localhost:9/v1"})),
                ("broken", serde_json::json!({"apiKeyEnv": "TEST_OPENAI_KEY_BROKEN"})),
            ]),
        );
        let env = |var: &str| match var {
            "OPENAI_API_KEY" => Some("test-default-secret".into()),
            "TEST_OPENAI_KEY_WORK" => Some("test-work-secret".into()),
            "TEST_OPENAI_KEY_PROXY" => Some("test-proxy-secret".into()),
            _ => None,
        };
        let reporter = Reporter::new(&cfg.alerts, None, vec![]);
        let (logs, guard) = capture_with_issues(&reporter);
        let loaded = load_providers(&cfg, "faux", KeyFiles::default(), &reporter, env, &MockKeychain::default(), &ManagedStore::None).unwrap();
        drop(guard);
        // 一次性加载全部声明的账号；失败的可选账号只 warn
        assert_eq!(names(&loaded), ["faux/default", "openai/default", "openai/proxy", "openai/work"]);
        assert_eq!(loaded.unavailable.keys().map(AccountKey::label).collect::<Vec<_>>(), ["openai/broken"]);
        let logs = logs.0.lock().unwrap().clone();
        let loaded_logs: Vec<_> = logs.iter().filter(|l| l.contains("api key loaded")).collect();
        assert_eq!(loaded_logs.len(), 3, "{logs:?}");
        assert!(loaded_logs.iter().any(|l| l.contains("account=work") && l.contains("key_source=env TEST_OPENAI_KEY_WORK")), "{loaded_logs:?}");
        assert!(logs.iter().any(|l| l.contains("account unavailable") && l.contains("account=broken")), "{logs:?}");
        assert!(!logs.iter().any(|l| l.contains("-secret")), "{logs:?}");
        reporter.report(IssueEvent::new(Severity::Error, "llm_auth", "llm", "test-default-secret test-work-secret test-proxy-secret"));
        reporter.flush(Duration::from_secs(1)).await;
        let events = reporter.recent(None, 0, 100);
        assert_eq!(events.iter().find(|e| e.kind == "llm_auth").unwrap().message, "[redacted] [redacted] [redacted]");
        // 一次 typed account_unavailable，没有 log_warn 重复
        assert_eq!(events.iter().filter(|e| e.kind == "account_unavailable").count(), 1, "{events:?}");
        assert!(!events.iter().any(|e| e.kind == "log_warn"), "{events:?}");
        let unavailable = events.iter().find(|e| e.kind == "account_unavailable").expect("account_unavailable issue");
        assert_eq!(unavailable.severity, Severity::Warn);
        assert_eq!((unavailable.scope.provider.as_deref(), unavailable.scope.account.as_deref()), (Some("openai"), Some("broken")));
        assert_eq!(unavailable.details, serde_json::json!({"provider": "openai", "account": "broken", "reason": "source_error"}));
        let json = serde_json::to_string(&events).unwrap();
        assert!(json.contains(r#""account":"broken""#) && !json.contains("-secret"), "{json}");
        // 被 profile 作为 account 引用 ⇒ required：失败即启动失败
        let profile = cfg.profiles.get_mut("default").unwrap();
        profile.provider = Some("openai".into());
        profile.account = Some("broken".into());
        let e = load_providers(&cfg, "faux", KeyFiles::default(), &Reporter::noop(), env, &MockKeychain::default(), &ManagedStore::None).err().unwrap();
        assert_eq!(e.to_string(), "OpenAI API key env TEST_OPENAI_KEY_BROKEN is not set");
        // required 账号在该 provider 下根本没有配置（profile 解析到了别的 provider）
        let e = load_providers(&cfg, "faux", KeyFiles::default(), &Reporter::noop(), env, &MockKeychain::default(), &ManagedStore::None);
        assert!(e.is_err());
        let mut other = cfg.clone();
        other.profiles.get_mut("default").unwrap().provider = Some("anthropic".into());
        let e = load_providers(&other, "faux", KeyFiles::default(), &Reporter::noop(), env, &MockKeychain::default(), &ManagedStore::None).err().unwrap();
        assert_eq!(e.to_string(), "account 'broken' is not configured for provider anthropic");
        // 命名账号不看 OPENAI_API_KEY / CLI 文件：未声明来源 + 无受管条目 ⇒ not found
        cfg.providers.insert("openai".into(), openai_accounts(&[("work", serde_json::json!({}))]));
        cfg.profiles.get_mut("default").unwrap().account = Some("work".into());
        let e = load_providers(&cfg, "faux", KeyFiles::default(), &Reporter::noop(), env, &MockKeychain::default(), &ManagedStore::None).err().unwrap();
        assert!(e.to_string().starts_with("OpenAI API key not found for account 'work'"), "{e}");
        // 受管 Keychain 条目 sub-bot / openai/work
        let kc = MockKeychain::with([(("sub-bot", "openai/work"), Ok("test-managed-work"))]);
        let loaded = load_providers(&cfg, "faux", KeyFiles::default(), &Reporter::noop(), env, &kc, &ManagedStore::Keychain { service: "sub-bot".into() }).unwrap();
        assert_eq!(names(&loaded), ["faux/default", "openai/default", "openai/work"]);
        // defaultAccount 指向命名账号时它是 needed provider 的必需账号
        let mut cfg = config();
        cfg.providers.insert("openai".into(), crate::config::ProviderConfig { default_account: Some("work".into()), ..openai_accounts(&[("work", serde_json::json!({}))]) });
        assert_eq!(required_accounts(&cfg, "openai").into_iter().map(|k| k.label()).collect::<Vec<_>>(), ["openai/work"]);
    }

    /// 回归：provider 只被 profile 以命名账号使用时，其默认账号不是必需的（README「同一 provider 多账号」）。
    #[test]
    fn provider_used_only_via_named_profile_account_does_not_require_default_account() {
        let dir = std::env::temp_dir().join(format!("sub-bot-required-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ci.key"), "test-anthropic-ci\n").unwrap();
        let path = dir.join("sub-bot.json");
        let value = serde_json::json!({
            "defaultProvider": "openai",
            "providers": {"anthropic": {"accounts": {"ci": {"apiKeyFile": "ci.key"}}}},
            "profiles": {"claude": {"provider": "anthropic", "account": "ci", "workspaceRoots": ["."]}}
        });
        std::fs::write(&path, value.to_string()).unwrap();
        let cfg = Config::load(&path).unwrap();
        let labels = |cfg: &Config| required_accounts(cfg, "openai").into_iter().map(|k| k.label()).collect::<Vec<_>>();
        assert_eq!(labels(&cfg), ["anthropic/ci", "openai/default"]);
        let env = |var: &str| (var == "OPENAI_API_KEY").then(|| "test-openai-default".to_string());
        let kc = MockKeychain::default();
        let loaded = load_providers(&cfg, "openai", KeyFiles::default(), &Reporter::noop(), env, &kc, &ManagedStore::None).unwrap();
        assert_eq!(names(&loaded), ["anthropic/ci", "faux/default", "openai/default"]);
        assert!(loaded.unavailable.is_empty());
        // 默认 provider 的默认账号仍是必需的（typed，可展示）
        let e = load_providers(&cfg, "openai", KeyFiles::default(), &Reporter::noop(), |_| None, &kc, &ManagedStore::None).err().unwrap();
        assert_eq!(e.downcast_ref::<KeyConfigError>(), Some(&not_configured("openai")));
        // profile 不写 account ⇒ anthropic 默认账号重新变为必需
        let mut implicit = cfg.clone();
        implicit.profiles.get_mut("claude").unwrap().account = None;
        assert_eq!(labels(&implicit), ["anthropic/default", "openai/default"]);
        let e = load_providers(&implicit, "openai", KeyFiles::default(), &Reporter::noop(), env, &kc, &ManagedStore::None).err().unwrap();
        assert_eq!(e.downcast_ref::<KeyConfigError>(), Some(&not_configured("anthropic")));
        // 全局默认模型推断出的 provider 的默认账号也是必需的
        let mut claude_default = cfg.clone();
        claude_default.default_model = "claude-sonnet-4-5".into();
        assert_eq!(labels(&claude_default), ["anthropic/ci", "anthropic/default", "openai/default"]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn key_config_errors_are_typed_and_source_errors_are_not() {
        let mut cfg = config();
        cfg.providers.insert("openai".into(), openai_accounts(&[("work", serde_json::json!({})), ("broken", serde_json::json!({"apiKeyEnv": "TEST_OPENAI_KEY_BROKEN"}))]));
        let profile = cfg.profiles.get_mut("default").unwrap();
        profile.provider = Some("openai".into());
        profile.account = Some("work".into());
        let kc = MockKeychain::default();
        let load = |cfg: &Config| load_providers(cfg, "faux", KeyFiles::default(), &Reporter::noop(), |_| None, &kc, &ManagedStore::None).err().unwrap();
        // 命名账号 key 未找到
        let e = load(&cfg);
        assert!(e.downcast_ref::<KeyConfigError>().is_some_and(|k| k.0.starts_with("OpenAI API key not found for account 'work'")), "{e}");
        // 必需账号在解析出的 provider 下未声明
        let mut other = cfg.clone();
        other.profiles.get_mut("default").unwrap().provider = Some("anthropic".into());
        let e = load(&other);
        assert_eq!(e.downcast_ref::<KeyConfigError>().map(ToString::to_string).as_deref(), Some("account 'work' is not configured for provider anthropic"));
        // 来源读取失败（KeyLoadError::Source）保持无类型
        cfg.profiles.get_mut("default").unwrap().account = Some("broken".into());
        let e = load(&cfg);
        assert!(e.downcast_ref::<KeyConfigError>().is_none(), "{e}");
        assert_eq!(e.to_string(), "OpenAI API key env TEST_OPENAI_KEY_BROKEN is not set");
    }

    /// openai 多账号 hub：账号 default / work / proxy 已加载（RecordingProvider），backup 配置了但“加载失败”。
    pub(crate) fn multi_hub(edit: impl FnOnce(&mut Profile)) -> (Arc<Hub>, BTreeMap<&'static str, Seen>) {
        let mut hub = Hub::new(config(), "faux", None, None).unwrap();
        let inner = Arc::get_mut(&mut hub).unwrap();
        inner.issues = Reporter::new(&inner.config.alerts, None, vec![]);
        // 隔离测试环境：Hub::new 可能从真实环境变量（如 ANTHROPIC_API_KEY）加载了其它 provider
        inner.providers.retain(|k, _| k.provider == "faux");
        inner.config.providers.insert("openai".into(), openai_accounts(&[("work", serde_json::json!({})), ("proxy", serde_json::json!({})), ("backup", serde_json::json!({}))]));
        let mut seen = BTreeMap::new();
        for (name, models) in [("default", vec!["gpt-deep-1"]), ("work", vec!["gpt-deep-2"]), ("proxy", vec!["gpt-deep-3"])] {
            let s = Seen::default();
            inner.providers.insert(AccountKey::new("openai", name), Arc::new(RecordingProvider { id: "openai", seen: s.clone(), models }));
            seen.insert(name, s);
        }
        inner.unavailable.insert(AccountKey::new("openai", "backup"), "cannot read /private/startup-detail".into());
        let profile = inner.config.profiles.get_mut("default").unwrap();
        profile.provider = Some("openai".into());
        profile.model = Some("gpt-4.1".into());
        edit(profile);
        (hub, seen)
    }

    #[tokio::test]
    async fn session_account_selection_and_allowed_accounts() {
        let req = |account: &str| SessionRequest { account: Some(account.into()), ..Default::default() };
        let (hub, seen) = multi_hub(|_| {});
        let client = &hub.config.clients[0];
        let h = hub.create_session(client, SessionRequest::default()).unwrap();
        assert_eq!(h.account, "default");
        assert_eq!(hub.session_view(&h)["account"], "default");
        assert_eq!(h.scope().account.as_deref(), Some("default"));
        // 缺省只允许自身账号；未知账号与不允许的账号同样是 AccountNotAllowed
        for name in ["work", "ghost"] {
            let e = hub.create_session(client, req(name)).err().unwrap();
            assert!(e.is::<AccountNotAllowed>());
            assert_eq!(e.to_string(), format!("account '{name}' is not allowed in profile 'default' (allowedAccounts)"));
        }
        assert_eq!(hub.allowed_accounts(&hub.config.profiles["default"]), ["default"]);

        let (hub, seen_work) = multi_hub(|p| {
            p.account = Some("work".into());
            p.allowed_accounts = Some(vec!["work".into(), "default".into(), "backup".into()]);
        });
        let client = &hub.config.clients[0];
        let h = hub.create_session(client, SessionRequest::default()).unwrap();
        assert_eq!(h.account, "work");
        prompt_and_wait(&h, "hello").await;
        assert_eq!(seen_work["work"].lock().unwrap().len(), 1);
        let last = h.agent.messages().await.into_iter().rev().find_map(|m| if let Message::Assistant(a) = m { Some(a) } else { None }).unwrap();
        assert_eq!(last.account.as_deref(), Some("work"));
        assert_eq!(hub.create_session(client, req("default")).unwrap().account, "default");
        assert!(hub.create_session(client, req("proxy")).err().unwrap().is::<AccountNotAllowed>());
        // 允许但启动时加载失败：普通 400 错误，不含启动错误细节
        let e = hub.create_session(client, req("backup")).err().unwrap();
        assert!(!e.is::<AccountNotAllowed>());
        assert_eq!(e.to_string(), "account 'backup' of provider openai is unavailable (it failed to load at startup; see server logs)");
        // 其它 provider：profile.account 不适用，只允许该 provider 的默认账号
        assert!(hub.create_session(client, SessionRequest { provider: Some("faux".into()), account: Some("work".into()), ..Default::default() }).err().unwrap().is::<AccountNotAllowed>());
        assert_eq!(hub.create_session(client, SessionRequest { provider: Some("faux".into()), ..Default::default() }).unwrap().account, "default");

        let (hub, _) = multi_hub(|p| p.allowed_accounts = Some(vec!["*".into()]));
        let client = &hub.config.clients[0];
        assert_eq!(hub.create_session(client, req("proxy")).unwrap().account, "proxy");
        for name in ["ghost", "backup"] {
            assert!(hub.create_session(client, req(name)).err().unwrap().is::<AccountNotAllowed>(), "{name}");
        }
        assert_eq!(hub.allowed_accounts(&hub.config.profiles["default"]), ["default", "proxy", "work"]);
        drop(seen);
    }

    #[tokio::test]
    async fn models_cache_is_per_account() {
        let (hub, _) = multi_hub(|_| {});
        let ids = |list: Vec<ProviderModel>| list.into_iter().map(|m| format!("{}/{}:{}", m.provider, m.account, m.model.id)).collect::<Vec<_>>();
        assert_eq!(ids(hub.list_models_filtered(true, Some("openai"), Some("work")).await.unwrap()), ["openai/work:gpt-deep-2"]);
        assert_eq!(ids(hub.list_models_filtered(true, Some("openai"), None).await.unwrap()), ["openai/default:gpt-deep-1"]);
        // 不指定账号：每个 provider 只查默认账号
        assert_eq!(ids(hub.list_models_filtered(true, None, None).await.unwrap()), ["faux/default:faux", "openai/default:gpt-deep-1"]);
        let keys: Vec<_> = hub.models_cache.lock().await.keys().map(AccountKey::label).collect();
        assert_eq!(keys, ["faux/default", "openai/default", "openai/work"]);
        assert_eq!(hub.list_models_filtered(true, None, Some("work")).await.unwrap_err().to_string(), "account filter requires provider");
        assert_eq!(hub.list_models_filtered(true, Some("openai"), Some("ghost")).await.unwrap_err().to_string(), "account 'ghost' is not configured for provider openai");
        // 会话的 latest: 别名按会话账号的目录解析
        let (hub, _) = multi_hub(|p| {
            p.account = Some("work".into());
            p.deep_model = Some("latest:gpt-deep".into());
        });
        let h = hub.create_session(&hub.config.clients[0], SessionRequest { model: None, depth: Some(Depth::Deep), ..Default::default() }).unwrap();
        prompt_and_wait(&h, "hello").await;
        assert_eq!(h.routing().model, "gpt-deep-2");
    }

    /// 总是以 429 insufficient_quota 结束的 provider。
    struct QuotaProvider(Arc<Mutex<usize>>);
    impl Provider for QuotaProvider {
        fn id(&self) -> &str {
            "openai"
        }
        fn stream(&self, req: agent_ai::Request, _: tokio_util::sync::CancellationToken) -> agent_ai::EventStream {
            *self.0.lock().unwrap() += 1;
            let error = r#"OpenAI HTTP 429 Too Many Requests (chat API): {"error":{"type":"insufficient_quota","message":"You exceeded your current quota"}}"#;
            Box::pin(futures::stream::iter([agent_ai::AssistantEvent::Error { message: agent_ai::AssistantMessage::failed(&req.model, agent_ai::StopReason::Error, error) }]))
        }
    }

    #[tokio::test]
    async fn failover_switches_account_reports_issue_and_tags_messages() {
        let (mut hub, seen) = multi_hub(|p| p.account = Some("work".into()));
        let calls = Arc::new(Mutex::new(0));
        let inner = Arc::get_mut(&mut hub).unwrap();
        inner.providers.insert(AccountKey::new("openai", "work"), Arc::new(QuotaProvider(calls.clone())));
        // 账号级 fallbackAccounts（profile 未设置 fallbackAccounts）；backup 未加载被跳过
        inner.config.providers.get_mut("openai").unwrap().accounts.get_mut("work").unwrap().fallback_accounts = vec!["backup".into(), "default".into()];
        inner.config.providers.get_mut("openai").unwrap().failover_cooldown_secs = Some(3600);
        let client = hub.config.clients[0].clone();
        let (logs, guard) = capture_with_issues(&hub.issues);
        let h = hub.create_session(&client, SessionRequest::default()).unwrap();
        prompt_and_wait(&h, "hello").await;
        drop(guard);
        let last = h.agent.messages().await.into_iter().rev().find_map(|m| if let Message::Assistant(a) = m { Some(a) } else { None }).unwrap();
        assert_eq!((last.account.as_deref(), last.text().as_str(), last.error_message.as_deref()), (Some("default"), "echo: hello", None));
        assert_eq!((*calls.lock().unwrap(), seen["default"].lock().unwrap().len()), (1, 1));
        assert_eq!(h.account, "work");
        hub.issues.flush(Duration::from_secs(2)).await;
        let issues = hub.issues.recent(Some("default"), 0, 100);
        let failover: Vec<_> = issues.iter().filter(|e| e.kind == "account_failover").collect();
        assert_eq!(failover.len(), 1, "{issues:?}");
        assert_eq!(failover[0].severity, Severity::Warn);
        assert_eq!(failover[0].details, serde_json::json!({"from": "work", "to": "default", "reason": "quota", "attempt": 1}));
        assert_eq!(failover[0].scope.account.as_deref(), Some("default"));
        assert!(!issues.iter().any(|e| e.kind == "llm_retry"));
        // failover WARN 日志带 issue="typed"：不会再多一条 log_warn
        let all = hub.issues.recent(None, 0, 100);
        assert!(!all.iter().any(|e| e.kind == "log_warn"), "{all:?}");
        let logs = logs.0.lock().unwrap().clone();
        assert!(logs.iter().any(|l| l.starts_with("span:session_run") && l.contains("account=work")), "{logs:?}");
        assert!(logs.iter().any(|l| l.contains("session created") && l.contains("account=work")), "{logs:?}");
        // 冷却期内的新会话直接从 default 开始，不再打 work
        let h2 = hub.create_session(&client, SessionRequest::default()).unwrap();
        prompt_and_wait(&h2, "again").await;
        assert_eq!(*calls.lock().unwrap(), 1);
        // 没有 fallback 的账号：错误照常上报，scope 带账号
        let (mut hub, _) = multi_hub(|p| p.account = Some("work".into()));
        Arc::get_mut(&mut hub).unwrap().providers.insert(AccountKey::new("openai", "work"), Arc::new(QuotaProvider(Default::default())));
        let h = hub.create_session(&hub.config.clients[0], SessionRequest::default()).unwrap();
        prompt_and_wait(&h, "hello").await;
        hub.issues.flush(Duration::from_secs(2)).await;
        let issues = hub.issues.recent(Some("default"), 0, 100);
        let error = issues.iter().find(|e| e.kind == "llm_rate_limit").expect("rate limit issue");
        assert_eq!(error.scope.account.as_deref(), Some("work"));
        assert!(!issues.iter().any(|e| e.kind == "account_failover"));
    }
}
