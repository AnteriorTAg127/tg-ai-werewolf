//! AI 玩家驱动：把 `werewolf-ai` 的决策接进主持层（`docs/PLAN.md` M4）。
//!
//! - AI 座位没有 Telegram 用户：私聊/禁言自动跳过，发言由 Bot 以「N 号：…」代发；
//! - 决策时机：夜间各自行动、轮到自己发言、投票阶段开 Poll 后一次性投票；
//! - 每个决策都留 `Trace`（两轮 prompt + 原始响应），有库就落 `ai_traces` 表。

use std::collections::{BTreeMap, BTreeSet};

use werewolf_ai::{
    AiContext, ChatRequest, DecisionOutcome, DecisionSource, Engine, Provider, Trace, decision,
};
use werewolf_core::{Action, Faction, NightStage, Phase, Role, Seat, Visibility};
use werewolf_store::Store;
use werewolf_tg::port::BotPort;
use werewolf_tg::table::Table;

/// 一次驱动最多产生的决策数（防御死循环）。
const MAX_DECISIONS_PER_DRIVE: usize = 12;

/// 同一个决策被核心连续拒绝多少次后放弃本轮，避免每次 tick 都重新问模型。
const MAX_REJECTED_ATTEMPTS: u8 = 2;

/// 一个 AI 在当前局/阶段/夜段里的决策键。
type DecisionKey = (u64, u32, Phase, NightStage, Seat);

/// AI 的去重与失败标记快照，用于异步 worker 的乐观执行/回滚。
///
/// 只保存影响「同一决策是否还要再问一次」的标记；`generation`、`trace_seq`
/// 与 provider 预算不在此列，回滚时不会被重置。
#[derive(Clone, Debug, Default)]
pub struct DecisionMarks {
    /// 快照所属的决策代际。跨局回滚旧快照时直接忽略，避免覆盖新局标记。
    generation: u64,
    acted: BTreeSet<DecisionKey>,
    spoke: BTreeSet<(u64, u32, Phase, Seat)>,
    acted_on: BTreeSet<(u64, Phase, Seat)>,
    voted: BTreeSet<(u64, u32, Phase, Seat)>,
    rejected: BTreeMap<DecisionKey, u8>,
}

/// AI 玩家集合与它们的决策引擎。
pub struct AiRunner {
    engine: Engine<Box<dyn Provider + Send>>,
    /// 已行动标记：`(天, 阶段, 座位)`，避免同一夜/同一轮重复行动。
    acted: BTreeSet<DecisionKey>,
    /// 已发言标记。
    spoke: BTreeSet<(u64, u32, Phase, Seat)>,
    /// 「一次性阶段」的幂等标记（上警 / 移交警徽），与天数无关。
    acted_on: BTreeSet<(u64, Phase, Seat)>,
    /// 已投票标记。
    voted: BTreeSet<(u64, u32, Phase, Seat)>,
    /// 决策代际：每次开新局/恢复重建时递增，所有去重键都带它。
    generation: u64,
    /// 被核心拒绝的连续次数（按决策键）。达到上限后本轮放弃，避免无限重问。
    rejected: BTreeMap<DecisionKey, u8>,
    trace_seq: u64,
    /// `trace_seq` 所属的局：换局必须从 1 重新数，否则第 2 局的轨迹会按主键覆盖第 1 局。
    trace_game: Option<String>,
    /// 模型输出不合法时的纠正重试次数（来自 provider 运行时配置）。
    correction_retries: u8,
}

impl AiRunner {
    /// 用给定 provider 建一个 AI 驱动。
    #[must_use]
    pub fn new(provider: Box<dyn Provider + Send>) -> Self {
        let correction_retries = provider.runtime_config().retry.min(5);
        Self {
            engine: Engine::new(provider),
            acted: BTreeSet::new(),
            spoke: BTreeSet::new(),
            acted_on: BTreeSet::new(),
            voted: BTreeSet::new(),
            generation: 0,
            rejected: BTreeMap::new(),
            trace_seq: 0,
            trace_game: None,
            correction_retries,
        }
    }

    /// 克隆当前去重/失败标记；在把 AI 决策提交给异步 worker 前调用。
    #[must_use]
    pub fn snapshot_marks(&self) -> DecisionMarks {
        DecisionMarks {
            generation: self.generation,
            acted: self.acted.clone(),
            spoke: self.spoke.clone(),
            acted_on: self.acted_on.clone(),
            voted: self.voted.clone(),
            rejected: self.rejected.clone(),
        }
    }

    /// 回滚到快照中的去重/失败标记。
    ///
    /// 只恢复 `acted` / `spoke` / `acted_on` / `voted` / `rejected`；不改
    /// `generation`、`trace_seq`、`trace_game`、provider 预算或已落库的 trace。
    /// 若快照属于旧局（`begin_game` 之后代际已变），本次回滚被忽略，防止把
    /// 新局已经产生的标记清掉。Room 只在判定某个异步 AI 结果过期、丢弃它时调用。
    pub fn restore_marks(&mut self, marks: DecisionMarks) {
        if marks.generation != self.generation {
            tracing::warn!(
                snapshot_generation = marks.generation,
                current_generation = self.generation,
                "忽略跨局 AI 决策标记回滚"
            );
            return;
        }
        self.acted = marks.acted;
        self.spoke = marks.spoke;
        self.acted_on = marks.acted_on;
        self.voted = marks.voted;
        self.rejected = marks.rejected;
    }

    /// 开新局/恢复重建：清掉上一局的去重与失败计数，并递增代际。
    ///
    /// `AiRunner` 只会被 `spawn_room` 创建一次；不清理的话第二局 day 又回到 1，
    /// `(day, phase, seat)` 形式的旧标记会把第二局所有 AI 动作都当成“已做过”。
    pub fn begin_game(&mut self, _game_id: &str) {
        self.acted.clear();
        self.spoke.clear();
        self.acted_on.clear();
        self.voted.clear();
        self.rejected.clear();
        self.generation = self.generation.wrapping_add(1);
        self.trace_seq = 0;
        // 下一次写轨迹时从 store 的 MAX(seq) 续，保留历史记录且不复用主键。
        self.trace_game = None;
        // `ConfiguredProvider` 把单局 token 预算挂在 provider 上；换局必须清零，
        // 否则第二局会继承上一局已经花掉的额度。
        self.engine.provider_mut().reset_game_budget();
    }

    /// 从 store 恢复本局已有的最大轨迹序号。
    ///
    /// 恢复后 `next_trace_seq` 会从 `MAX(seq)+1` 继续；`append_trace` 是
    /// `INSERT OR IGNORE`，但续号可避免新轨迹被旧主键静默丢弃。
    pub fn restore_trace_seq(&mut self, store: Option<&Store>, game_id: &str) {
        let max = store
            .and_then(|s| s.max_trace_seq(game_id).ok())
            .unwrap_or(0);
        self.trace_seq = max;
        self.trace_game = Some(game_id.to_string());
        tracing::info!(game_id, max, "AI 轨迹序号从已有记录续写");
    }

    /// 下一条轨迹的序号。
    ///
    /// `ai_traces` 主键是 `(game_id, seq)`：跨局/恢复时不能从 1 重新数，否则
    /// `append_trace` 的 `INSERT OR IGNORE` 会静默丢弃新轨迹，或者旧代码的
    /// `INSERT OR REPLACE` 会覆盖本局历史。这里一律从 store 的 `MAX(seq)` 续号。
    fn next_trace_seq(&mut self, game_id: &str, store: Option<&Store>) -> u64 {
        match &self.trace_game {
            Some(current) if current == game_id => {}
            _ => {
                let max = store
                    .and_then(|s| s.max_trace_seq(game_id).ok())
                    .unwrap_or(0);
                self.trace_seq = max;
                self.trace_game = Some(game_id.to_string());
            }
        }
        self.trace_seq = self.trace_seq.saturating_add(1);
        self.trace_seq
    }

    fn decision_key(&self, day: u32, phase: Phase, stage: NightStage, seat: Seat) -> DecisionKey {
        (self.generation, day, phase, stage, seat)
    }

    /// 记录一次被拒。达到上限后返回 true（调用方应标记本轮放弃并写失败轨迹）。
    fn reject(&mut self, key: DecisionKey) -> bool {
        let count = self.rejected.entry(key).or_insert(0);
        *count = count.saturating_add(1);
        *count >= MAX_REJECTED_ATTEMPTS
    }

    /// provider 名称（日志/状态用）。
    #[must_use]
    pub fn provider_name(&self) -> &str {
        self.engine.provider_name()
    }

    /// 法官阶段播报（`ai.host_narration`）：LLM 润色一句播报；失败返回 `None`
    /// （模板文案照常由主持层发出，面板不受影响）。
    pub fn narrate(
        &mut self,
        day: u32,
        phase: Phase,
        public: &[String],
        store: Option<&Store>,
        game_id: &str,
    ) -> Option<String> {
        let system = "你是 Telegram 狼人杀群的法官。用不超过 60 个汉字做一句阶段播报：\
                      冷静、有仪式感、信息克制；绝不泄露任何角色身份或夜间行动。\
                      只输出 JSON：{\"speech\":\"播报内容\"}。"
            .to_string();
        let recent = public.iter().rev().take(6).cloned().collect::<Vec<_>>();
        let recent: Vec<String> = recent.into_iter().rev().collect();
        let user = format!(
            "第 {day} 天 · {} 阶段。\n最近的公开记录：\n{}\n请给出一句播报。",
            phase.zh(),
            if recent.is_empty() {
                "（暂无）".to_string()
            } else {
                recent.join("\n")
            }
        );
        self.plain_chat(system, user, store, game_id, "narration")
    }

    /// 局后复盘（`ai.review`）：按全场角色与结果生成复盘短文；入库供面板查看。
    ///
    /// 返回 `None` 表示 LLM 不可用（不阻塞对局收尾）。
    pub fn review<P: BotPort>(
        &mut self,
        table: &Table<P>,
        store: Option<&Store>,
        game_id: &str,
    ) -> Option<String> {
        let state = table.state();
        let mut lines = vec![format!(
            "胜负：{}（第 {} 天结束）",
            state
                .result()
                .map_or("未结束".to_string(), |r| r.zh().to_string()),
            state.day()
        )];
        for seat in 1..=state.board().seats() {
            if let Some(p) = state.player(seat) {
                lines.push(format!(
                    "{seat} 号：{}，{}",
                    p.role.zh(),
                    if p.alive { "存活" } else { "出局" }
                ));
            }
        }
        let system = "你是狼人杀复盘的讲评人。根据全场身份与胜负，写 120 字以内的复盘：\
                      点出胜负手、最关键的误判，语气克制、不人身攻击。只输出 JSON：\
                      {\"speech\":\"复盘内容\"}。"
            .to_string();
        let user = lines.join("\n");
        let text = self.plain_chat(system.clone(), user.clone(), store, game_id, "review")?;
        if let Some(store) = store {
            let payload =
                serde_json::json!({"text": text, "request": {"system": system, "user": user}});
            if let Err(err) = store.append_review(game_id, &payload.to_string()) {
                tracing::warn!(%err, "复盘落库失败");
            }
        }
        Some(text)
    }

    /// 非对局决策的单轮补全：解析 `speech` 字段，失败退化为纯文本。
    fn plain_chat(
        &mut self,
        system: String,
        user: String,
        store: Option<&Store>,
        game_id: &str,
        source: &str,
    ) -> Option<String> {
        let request = ChatRequest {
            system,
            user,
            temperature: 0.5,
            max_tokens: 320,
        };
        let response = match self.engine.provider_mut().as_mut().complete(&request) {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(%err, source, "AI 主持人调用失败，回退模板");
                return None;
            }
        };
        let text = decision::parse_decision(&response.text)
            .and_then(|d| d.speech)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| response.text.trim().trim_matches('"').to_string());
        if text.trim().is_empty() {
            return None;
        }
        if let Some(store) = store {
            let seq = self.next_trace_seq(game_id, Some(store));
            let payload = serde_json::json!({
                "seat": null,
                "source": source,
                "request": {"system": request.system, "user": request.user},
                "raw_response": response.text,
                "decision": {"speech": text},
            });
            if let Err(err) = store.append_trace(game_id, seq, &payload.to_string()) {
                tracing::warn!(%err, "AI 轨迹落库失败");
            }
        }
        Some(text)
    }

    /// AI 猎人开枪选人：问一次模型，失败回退到「随机一个存活者」。
    ///
    /// 旧实现固定带走向量里的第一个座位，线上等于「AI 猎人必刀 1 号」，
    /// 玩家几局就能反推并利用。
    pub fn hunter_shot<P: BotPort>(
        &mut self,
        table: &Table<P>,
        hunter: Seat,
        store: Option<&Store>,
        game_id: &str,
        speech_log: &[String],
    ) -> Option<Seat> {
        let alive = table.state().alive_seats();
        let candidates: Vec<Seat> = alive.iter().copied().filter(|s| *s != hunter).collect();
        if candidates.is_empty() {
            return None;
        }
        let ctx = build_context(table, hunter, speech_log, &alive);
        let (outcome, trace) = self.engine.decide(&ctx);
        self.record_trace(store, game_id, hunter, &trace, &outcome);
        outcome
            .decision
            .target
            .or(outcome.decision.vote)
            .filter(|t| candidates.contains(t))
            .or_else(|| {
                candidates
                    .get(pick_index(candidates.len(), usize::from(hunter)))
                    .copied()
            })
    }

    /// 驱动一步：按当前阶段让该行动的 AI 行动，返回动作数量。
    pub fn drive<P: BotPort>(
        &mut self,
        table: &mut Table<P>,
        store: Option<&Store>,
        game_id: &str,
        speech_log: &mut Vec<String>,
    ) -> usize {
        let mut count = 0;
        for _ in 0..MAX_DECISIONS_PER_DRIVE {
            let did = match table.state().phase() {
                Phase::Night => self.night_action(table, store, game_id, speech_log),
                Phase::Dawn | Phase::Speaking | Phase::PkSpeaking | Phase::LastWords => {
                    self.speech(table, store, game_id, speech_log)
                }
                Phase::Voting | Phase::PkVoting => self.vote(table, store, game_id, speech_log),
                Phase::SheriffRun => self.sheriff_run(table),
                Phase::SheriffSpeech => self.speech(table, store, game_id, speech_log),
                Phase::SheriffVoting => self.vote(table, store, game_id, speech_log),
                Phase::Badge => self.badge(table),
                Phase::Lobby | Phase::Finished => false,
            };
            if !did {
                break;
            }
            count += 1;
        }
        count
    }

    fn night_action<P: BotPort>(
        &mut self,
        table: &mut Table<P>,
        store: Option<&Store>,
        game_id: &str,
        speech_log: &mut Vec<String>,
    ) -> bool {
        let state = table.state();
        let day = state.day();
        let phase = state.phase();
        let stage = state.night_stage();
        let alive = state.alive_seats();
        // 不是“找座位最小的那个 AI”，而是找核心当前真正等待的 AI 座位：
        // 这样最小的 AI 是村民时不会挡住后面的狼/预言家/女巫/守卫。
        let pending: Vec<Seat> = state
            .pending_actors()
            .into_iter()
            .filter(|s| table.is_ai(*s))
            .collect();
        for seat in pending {
            let key = self.decision_key(day, phase, stage, seat);
            if self.acted.contains(&key) {
                continue;
            }
            let Some(player) = table.state().player(seat) else {
                continue;
            };
            let role = player.role;
            let legal = table.state().legal_actions(seat);
            if legal.is_empty() {
                continue;
            }
            let ctx = build_context(table, seat, speech_log.as_slice(), &alive);
            let (mut outcome, mut trace) = self.engine.decide(&ctx);
            let mut fields = decision_fields(final_raw(&trace));
            let mut proposed = proposed_night_action(seat, role, stage, &outcome, &fields, &legal);
            let mut valid = proposed.as_ref().is_some_and(|a| legal.contains(a));
            if !valid && outcome.source != DecisionSource::Fallback {
                self.record_rejected_trace(
                    store,
                    game_id,
                    seat,
                    &trace,
                    &outcome,
                    "夜间动作/目标不在 core 的 legal_actions 内",
                );
                for _ in 0..self.correction_retries {
                    let mut retry_ctx = ctx.clone();
                    retry_ctx.private_notes.push(format!(
                        "上一次输出的动作或目标不在当前合法动作内。请只从合法动作里选择，\
                             可选动作：{legal:?}。仍用 JSON 字段 vote/target/action 表达。"
                    ));
                    let (second, second_trace) = self.engine.decide(&retry_ctx);
                    fields = decision_fields(final_raw(&second_trace));
                    proposed = proposed_night_action(seat, role, stage, &second, &fields, &legal);
                    outcome = second;
                    trace = second_trace;
                    valid = proposed.as_ref().is_some_and(|a| legal.contains(a));
                    if valid {
                        break;
                    }
                    self.record_rejected_trace(
                        store,
                        game_id,
                        seat,
                        &trace,
                        &outcome,
                        "夜间动作重试后仍不在 legal_actions 内，改用合法兜底",
                    );
                }
            }
            let action = proposed
                .filter(|a| legal.contains(a))
                .or_else(|| deterministic_fallback(seat, &legal));
            let Some(action) = action else {
                if self.reject(key) {
                    self.acted.insert(key);
                    return true;
                }
                continue;
            };
            self.record_trace(store, game_id, seat, &trace, &outcome);
            tracing::info!(seat, ?role, ?action, "AI 夜间行动");
            match table.act(Some(seat), action) {
                Ok(_) => {
                    self.rejected.remove(&key);
                    self.acted.insert(key);
                    return true;
                }
                Err(err) => {
                    tracing::warn!(seat, ?role, error = err.zh(), "AI 夜间行动被拒，留待重试");
                    self.record_rejected_trace(
                        store,
                        game_id,
                        seat,
                        &trace,
                        &outcome,
                        &format!("夜间动作被核心拒绝：{}", err.zh()),
                    );
                    if self.reject(key) {
                        self.acted.insert(key);
                        return true;
                    }
                }
            }
        }
        false
    }

    fn speech<P: BotPort>(
        &mut self,
        table: &mut Table<P>,
        store: Option<&Store>,
        game_id: &str,
        speech_log: &mut Vec<String>,
    ) -> bool {
        let state = table.state();
        let day = state.day();
        let phase = state.phase();
        let Some(speaker) = state.speaker() else {
            return false;
        };
        if !table.is_ai(speaker) || self.spoke.contains(&(self.generation, day, phase, speaker)) {
            return false;
        }
        let alive = state.alive_seats();
        let ctx = build_context(table, speaker, speech_log.as_slice(), &alive);
        let (outcome, trace) = self.engine.decide(&ctx);
        let text = outcome
            .decision
            .speech
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("{} 号发言：本轮先过。", speaker));
        self.record_trace(store, game_id, speaker, &trace, &outcome);
        self.spoke.insert((self.generation, day, phase, speaker));
        table.say_as(speaker, &text);
        // AI 发言与人类有效发言进入同一份有序 transcript：后发言的 AI 能在
        // `build_context` 里读到，不再只依赖 Telegram 群里的消息可见性。
        speech_log.push(format!("{speaker} 号：{text}"));
        // 说完立即把发言权交给下一位（AI 不需等满时长）。
        if let Err(err) = table.advance() {
            tracing::warn!(speaker, error = err.zh(), "AI 发言后推进失败");
        }
        true
    }

    fn vote<P: BotPort>(
        &mut self,
        table: &mut Table<P>,
        store: Option<&Store>,
        game_id: &str,
        speech_log: &mut Vec<String>,
    ) -> bool {
        if !table.poll_open() {
            return false;
        }
        let Some(candidates) = table.poll_candidates() else {
            return false;
        };
        let state = table.state();
        let day = state.day();
        let phase = state.phase();
        let stage = state.night_stage();
        let alive = state.alive_seats();
        // 以 core 的 vote_spec 为准：候选、合格选民、是否允许弃权都来自当前 Poll
        // 对应的 VoteSpec，不再从 alive 自己派生。
        let pending: Vec<Seat> = state
            .pending_actors()
            .into_iter()
            .filter(|s| table.is_ai(*s))
            .collect();
        for seat in pending {
            let key = (self.generation, day, phase, seat);
            if self.voted.contains(&key) {
                continue;
            }
            let Some(spec) = table.state().vote_spec_for(seat) else {
                continue;
            };
            if spec.phase != phase {
                continue;
            }
            let allowed: Vec<Seat> = spec
                .targets
                .iter()
                .copied()
                .filter(|t| *t != seat)
                .collect();
            let ctx = build_context(table, seat, speech_log.as_slice(), &alive);
            let (mut outcome, mut trace) = self.engine.decide(&ctx);
            let mut fields = decision_fields(final_raw(&trace));
            let mut choice = proposed_vote(&outcome, &fields);
            let mut valid = match choice {
                Some(VoteChoice::Abstain) => spec.allow_abstain,
                Some(VoteChoice::Target(t)) => {
                    allowed.contains(&t) && candidates.contains(&t) && t != seat
                }
                None => false,
            };
            if !valid && outcome.source != DecisionSource::Fallback {
                self.record_rejected_trace(
                    store,
                    game_id,
                    seat,
                    &trace,
                    &outcome,
                    "投票目标/弃权不在当前 VoteSpec 合法范围内",
                );
                for _ in 0..self.correction_retries {
                    let mut retry_ctx = ctx.clone();
                    retry_ctx.private_notes.push(format!(
                        "上一次 vote 不在当前合法选票内。请只投当前投票候选 {allowed:?}，\
                             或按规则明确写 vote:null 弃票（本投票 allow_abstain={}）。",
                        spec.allow_abstain
                    ));
                    let (second, second_trace) = self.engine.decide(&retry_ctx);
                    fields = decision_fields(final_raw(&second_trace));
                    choice = proposed_vote(&second, &fields);
                    outcome = second;
                    trace = second_trace;
                    valid = match choice {
                        Some(VoteChoice::Abstain) => spec.allow_abstain,
                        Some(VoteChoice::Target(t)) => {
                            allowed.contains(&t) && candidates.contains(&t) && t != seat
                        }
                        None => false,
                    };
                    if valid {
                        break;
                    }
                    self.record_rejected_trace(
                        store,
                        game_id,
                        seat,
                        &trace,
                        &outcome,
                        "投票重试后仍非法，改用确定性合法票/弃权",
                    );
                }
            }
            let choice = match choice {
                Some(choice) if valid => Some(choice),
                _ => deterministic_vote(&allowed, spec.allow_abstain),
            };
            let Some(choice) = choice else {
                if self.reject((self.generation, day, phase, stage, seat)) {
                    self.voted.insert(key);
                    return true;
                }
                continue;
            };
            self.record_trace(store, game_id, seat, &trace, &outcome);
            let accepted = match choice {
                VoteChoice::Target(target) => candidates
                    .iter()
                    .position(|c| *c == target)
                    .is_some_and(|index| table.record_poll_answer_seat(seat, &[index], None)),
                VoteChoice::Abstain => table.record_poll_answer_seat(seat, &[], None),
            };
            if accepted {
                self.rejected
                    .remove(&(self.generation, day, phase, stage, seat));
                self.voted.insert(key);
                match choice {
                    VoteChoice::Target(target) => tracing::info!(seat, target, "AI 投票"),
                    VoteChoice::Abstain => tracing::info!(seat, "AI 明确弃票"),
                }
                return true;
            }
            // 投票被拒（阶段已变/票箱已关）：不插标，等下一次驱动重试。
            tracing::warn!(seat, ?choice, "AI 投票被拒，留待重试");
            self.record_rejected_trace(
                store,
                game_id,
                seat,
                &trace,
                &outcome,
                "Poll 票箱拒绝 AI 投票（可能阶段已变或票箱已关）",
            );
            if self.reject((self.generation, day, phase, stage, seat)) {
                self.voted.insert(key);
                return true;
            }
        }
        false
    }

    /// 上警阶段：AI 按角色权重决定是否上警（确定性哈希，可复现）。
    fn sheriff_run<P: BotPort>(&mut self, table: &mut Table<P>) -> bool {
        let state = table.state();
        let day = state.day();
        let phase = state.phase();
        let stage = state.night_stage();
        let pending: Vec<Seat> = state
            .pending_actors()
            .into_iter()
            .filter(|s| table.is_ai(*s) && wants_badge(table, *s))
            .collect();
        for seat in pending {
            if self.acted_on.contains(&(self.generation, phase, seat)) {
                continue;
            }
            let legal = table.state().legal_actions(seat);
            let Some(action) = legal
                .iter()
                .find(|a| matches!(a, Action::SheriffRun { seat: s, run: true } if *s == seat))
            else {
                continue;
            };
            tracing::info!(seat, "AI 上警");
            match table.act(Some(seat), action.clone()) {
                Ok(_) => {
                    self.acted_on.insert((self.generation, phase, seat));
                    return true;
                }
                Err(err) => {
                    tracing::warn!(seat, error = err.zh(), "AI 上警被拒");
                    if self.reject((self.generation, day, phase, stage, seat)) {
                        self.acted_on.insert((self.generation, phase, seat));
                        return true;
                    }
                }
            }
        }
        false
    }

    /// 死亡警长为 AI 时：把警徽交给第一个存活的其他玩家（没有就撕毁）。
    fn badge<P: BotPort>(&mut self, table: &mut Table<P>) -> bool {
        let state = table.state();
        let Some(from) = state.pending_badge() else {
            return false;
        };
        if state.sheriff_badge_auto() {
            return false;
        }
        let day = state.day();
        let stage = state.night_stage();
        let phase = state.phase();
        if !table.is_ai(from) {
            return false;
        }
        // 配置开了「自动移交」就交给核心处理，AI 不要再抢一次（否则每次
        // `progress_hooks` 都会白烧一次调用）。
        if self
            .acted_on
            .contains(&(self.generation, Phase::Badge, from))
        {
            return false;
        }
        let legal = table.state().legal_actions(from);
        let action = legal
            .iter()
            .find(|a| {
                matches!(a, Action::BadgeTransfer { from: f, to: Some(to) } if *f == from && *to != from)
            })
            .or_else(|| {
                legal.iter().find(|a| {
                    matches!(a, Action::BadgeTransfer { from: f, to: None } if *f == from)
                })
            });
        let Some(action) = action else {
            return false;
        };
        tracing::info!(from, ?action, "AI 移交警徽");
        match table.act(Some(from), action.clone()) {
            Ok(_) => {
                self.rejected
                    .remove(&(self.generation, day, phase, stage, from));
                self.acted_on.insert((self.generation, Phase::Badge, from));
                true
            }
            Err(err) => {
                tracing::warn!(from, error = err.zh(), "AI 移交警徽被拒");
                if self.reject((self.generation, day, phase, stage, from)) {
                    self.acted_on.insert((self.generation, Phase::Badge, from));
                    return true;
                }
                false
            }
        }
    }

    fn record_trace(
        &mut self,
        store: Option<&Store>,
        game_id: &str,
        seat: Seat,
        trace: &Trace,
        outcome: &DecisionOutcome,
    ) {
        let seq = self.next_trace_seq(game_id, store);
        let Some(store) = store else {
            return;
        };
        let payload = serde_json::json!({
            "seat": seat,
            "source": format!("{:?}", outcome.source).to_lowercase(),
            "request": {"system": trace.request.system, "user": trace.request.user},
            "raw_response": trace.raw_response,
            "retry_request": trace.retry_request.as_ref().map(|r| serde_json::json!({"system": r.system, "user": r.user})),
            "retry_response": trace.retry_response,
            "decision": {
                "speech": outcome.decision.speech,
                "vote": outcome.decision.vote,
                "target": outcome.decision.target,
                "action": outcome.decision.action,
                "confidence": outcome.decision.confidence,
            },
        });
        if let Err(err) = store.append_trace(game_id, seq, &payload.to_string()) {
            tracing::warn!(%err, "AI 轨迹落库失败");
        }
    }

    /// 记录“模型给了动作/票，但 core 判定非法”的独立轨迹，避免只留下成功记录
    /// 或把非法票伪装成合法弃票。
    fn record_rejected_trace(
        &mut self,
        store: Option<&Store>,
        game_id: &str,
        seat: Seat,
        trace: &Trace,
        outcome: &DecisionOutcome,
        reason: &str,
    ) {
        let seq = self.next_trace_seq(game_id, store);
        let Some(store) = store else {
            return;
        };
        let payload = serde_json::json!({
            "seat": seat,
            "source": "validation_rejected",
            "reason": reason,
            "request": {"system": trace.request.system, "user": trace.request.user},
            "raw_response": trace.raw_response,
            "retry_request": trace.retry_request.as_ref().map(|r| serde_json::json!({"system": r.system, "user": r.user})),
            "retry_response": trace.retry_response,
            "decision": {
                "speech": outcome.decision.speech,
                "vote": outcome.decision.vote,
                "target": outcome.decision.target,
                "action": outcome.decision.action,
                "confidence": outcome.decision.confidence,
            },
        });
        if let Err(err) = store.append_trace(game_id, seq, &payload.to_string()) {
            tracing::warn!(%err, "AI 拒绝轨迹落库失败");
        }
    }
}

/// JSON 字段的三态：缺失 / 显式 null / 有值（另加非法类型）。
///
/// `Option<Seat>` 会把“没写 vote”和“写了 vote:null”压成同一个 `None`；投票时前者
/// 还可以回退到 target/action，后者必须明确视为弃票，不能被回退覆盖。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SeatField {
    #[default]
    Missing,
    Null,
    Seat(Seat),
    Invalid,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ActionField {
    #[default]
    Missing,
    Text(String),
    Invalid,
}

#[derive(Clone, Debug, Default)]
struct DecisionFields {
    vote: SeatField,
    target: SeatField,
    action: ActionField,
}

/// 从原始响应里取出第一个 JSON 对象（容忍代码围栏、前后解释文字）。
fn first_json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let bytes = raw.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&raw[start..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn seat_field(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> SeatField {
    match object.get(key) {
        None => SeatField::Missing,
        Some(serde_json::Value::Null) => SeatField::Null,
        Some(serde_json::Value::Number(n)) => n
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .map_or(SeatField::Invalid, SeatField::Seat),
        Some(_) => SeatField::Invalid,
    }
}

fn action_field(object: &serde_json::Map<String, serde_json::Value>) -> ActionField {
    match object.get("action") {
        None | Some(serde_json::Value::Null) => ActionField::Missing,
        Some(serde_json::Value::String(s)) => ActionField::Text(s.trim().to_ascii_lowercase()),
        Some(_) => ActionField::Invalid,
    }
}

/// 解析最终一次原始响应的字段存在性。无 JSON 时全部视为缺失（回退决策可用）。
fn decision_fields(raw: &str) -> DecisionFields {
    let Some(slice) = first_json_object(raw) else {
        return DecisionFields::default();
    };
    let Ok(serde_json::Value::Object(object)) = serde_json::from_str(slice) else {
        return DecisionFields::default();
    };
    DecisionFields {
        vote: seat_field(&object, "vote"),
        target: seat_field(&object, "target"),
        action: action_field(&object),
    }
}

/// 用「座位 + 天数」做一个稳定的伪随机下标：同一局面每次算出的结果一致，
/// 但不会永远是 0 号（避免「AI 猎人必刀 1 号」这种可被利用的确定性）。
fn pick_index(len: usize, salt: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let mixed = (salt.wrapping_mul(97) ^ (salt >> 3)).wrapping_mul(2_654_435_761);
    mixed % len
}

/// 取最终一次原始响应：`Retry` 时 `raw_response` 只是失败的草案，真正被
/// `decision()` 解析的是 `retry_response`。
fn final_raw(trace: &Trace) -> &str {
    trace
        .retry_response
        .as_deref()
        .unwrap_or(&trace.raw_response)
}

fn skip_text(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "skip"
            | "pass"
            | "none"
            | "null"
            | "abstain"
            | "abandon"
            | "noop"
            | "no_op"
            | "run_away"
            | "withdraw"
            | "不行动"
            | "跳过"
            | "放弃"
            | "弃权"
            | "空刀"
            | "退水"
    )
}

fn skip_action(seat: Seat, legal: &[Action]) -> Option<Action> {
    [
        Action::WolfKill { seat, target: None },
        Action::Vote { seat, target: None },
        Action::HunterShoot { seat, target: None },
        Action::Pass { seat },
        Action::Advance,
    ]
    .into_iter()
    .find(|action| legal.contains(action))
}

/// 模型重试后仍非法/缺失时的确定性兜底：优先“合法跳过/弃权/空刀”，
/// 其次才是 legal 中第一个合法动作（通常是某个合法目标）。
fn deterministic_fallback(seat: Seat, legal: &[Action]) -> Option<Action> {
    skip_action(seat, legal).or_else(|| legal.first().cloned())
}

/// 把 model 的夜间字段映射成 Action，不负责最终合法性（调用方用 legal_actions 校验）。
///
/// 关键点：夜间选目标只看 `target`；`action` 只是 heal/poison/guard 的语义，
/// 不再让 `target.or(decision.target).or(decision.action)` 把无目标模型输出
/// 误升级成一次行动。
fn proposed_night_action(
    seat: Seat,
    role: Role,
    stage: NightStage,
    outcome: &DecisionOutcome,
    fields: &DecisionFields,
    legal: &[Action],
) -> Option<Action> {
    if outcome.source == DecisionSource::Fallback {
        // 回退分支没有可靠 JSON 字段；语义由 heuristic 给出的 Decision 提供。
        let action = outcome.decision.action.as_deref();
        let target = outcome.decision.target;
        return match role {
            Role::Wolf => {
                if action.is_some_and(skip_text) || target.is_none() {
                    skip_action(seat, legal)
                } else {
                    target.map(|target| Action::WolfKill {
                        seat,
                        target: Some(target),
                    })
                }
            }
            Role::Seer => target
                .map(|target| Action::SeerCheck { seat, target })
                .or_else(|| skip_action(seat, legal)),
            Role::Witch => {
                // 无刀口/非 WitchSave 阶段核心不会给 WitchHeal；此时即使模型回退
                // 决策里带了 heal，也必须落到合法的“跳过”而不是伪造一次救人。
                if action.is_some_and(|s| matches!(s, "heal" | "save")) {
                    let heal = Action::WitchHeal { seat };
                    if legal.contains(&heal) {
                        Some(heal)
                    } else {
                        skip_action(seat, legal)
                    }
                } else if action.is_some_and(|s| matches!(s, "poison" | "poison_kill")) {
                    target.map(|target| Action::WitchPoison { seat, target })
                } else {
                    skip_action(seat, legal)
                }
            }
            Role::Guard => target
                .map(|target| Action::GuardProtect { seat, target })
                .or_else(|| skip_action(seat, legal)),
            _ => None,
        };
    }

    match role {
        Role::Wolf => {
            if is_skip(&fields.action) || fields.target == SeatField::Null {
                return skip_action(seat, legal);
            }
            match fields.target {
                SeatField::Seat(target) => Some(Action::WolfKill {
                    seat,
                    target: Some(target),
                }),
                _ => None,
            }
        }
        Role::Seer => {
            if is_skip(&fields.action) {
                return skip_action(seat, legal);
            }
            match fields.target {
                SeatField::Seat(target) => Some(Action::SeerCheck { seat, target }),
                SeatField::Null => skip_action(seat, legal),
                _ => None,
            }
        }
        Role::Guard => {
            if is_skip(&fields.action) {
                return skip_action(seat, legal);
            }
            match fields.target {
                SeatField::Seat(target) => Some(Action::GuardProtect { seat, target }),
                SeatField::Null => skip_action(seat, legal),
                _ => None,
            }
        }
        Role::Witch => {
            let action = match &fields.action {
                ActionField::Text(s) => Some(s.as_str()),
                _ => None,
            };
            if action.is_some_and(|s| matches!(s, "heal" | "save")) {
                let heal = Action::WitchHeal { seat };
                // 女巫解药只在 WitchSave 且核心给出合法动作时存在；药已用/无刀口/
                // WitchPoison 阶段模型仍说 heal 时，返回 None 让调用方走纠正与兜底。
                return legal.contains(&heal).then_some(heal);
            }
            if action.is_some_and(|s| matches!(s, "poison" | "poison_kill")) {
                return match fields.target {
                    SeatField::Seat(target) => Some(Action::WitchPoison { seat, target }),
                    _ => None,
                };
            }
            if is_skip(&fields.action) || fields.target == SeatField::Null {
                return skip_action(seat, legal);
            }
            match (stage, fields.target) {
                (NightStage::WitchPoison, SeatField::Seat(target)) => {
                    Some(Action::WitchPoison { seat, target })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_skip(action: &ActionField) -> bool {
    matches!(action, ActionField::Text(s) if skip_text(s))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoteChoice {
    Abstain,
    Target(Seat),
}

/// 显式 `vote:null` 是弃票；字段缺失不是。LLM 的 `target/action` 绝不回退覆盖
/// 投票字段，避免“模型说弃票，程序按 target 投成某人”。
fn proposed_vote(outcome: &DecisionOutcome, fields: &DecisionFields) -> Option<VoteChoice> {
    if outcome.source == DecisionSource::Fallback {
        return Some(
            outcome
                .decision
                .vote
                .map(VoteChoice::Target)
                .unwrap_or(VoteChoice::Abstain),
        );
    }
    match fields.vote {
        SeatField::Null => Some(VoteChoice::Abstain),
        SeatField::Seat(target) => Some(VoteChoice::Target(target)),
        SeatField::Missing | SeatField::Invalid => None,
    }
}

/// 非法票重试后仍失败时的确定性兜底：先选第一个合法候选（不把“非法目标”
/// 悄悄变成弃票），没有候选且允许弃权才弃权。
fn deterministic_vote(allowed: &[Seat], allow_abstain: bool) -> Option<VoteChoice> {
    allowed
        .first()
        .copied()
        .map(VoteChoice::Target)
        .or_else(|| allow_abstain.then_some(VoteChoice::Abstain))
}

fn is_teammate<P: BotPort>(table: &Table<P>, seat: Seat, other: Seat) -> bool {
    let state = table.state();
    match (state.player(seat), state.player(other)) {
        (Some(a), Some(b)) => {
            a.role.faction() == Faction::Wolf && b.role.faction() == Faction::Wolf
        }
        _ => false,
    }
}

/// 按视角构建 AI 上下文：只包含这一座位该知道的私密信息。
/// 组装一次 AI 决策的上下文（测试也用它，以便验证「不泄漏他人私密信息」）。
pub fn build_context<P: BotPort>(
    table: &Table<P>,
    seat: Seat,
    speech_log: &[String],
    alive: &[Seat],
) -> AiContext {
    let state = table.state();
    let Some(player) = state.player(seat) else {
        return AiContext {
            seat,
            role: Role::Villager,
            side: "好人阵营".to_string(),
            teammates: Vec::new(),
            private_notes: Vec::new(),
            public_log: Vec::new(),
            phase: state.phase(),
            day: state.day(),
            alive: alive.to_vec(),
            legal_targets: alive.to_vec(),
        };
    };
    let mut private_notes = Vec::new();
    let mut teammates = Vec::new();
    match player.role {
        Role::Wolf => {
            // 队友列表与 `pick_action` 的兜底共用同一份定义：**全部**狼（含已出局），
            // 否则旧代码只列活狼、兜底却按全座位找非队友，可能选中已死座位被核心拒绝。
            for other in state.players() {
                if other.seat != seat && is_teammate(table, seat, other.seat) {
                    teammates.push(other.seat);
                }
            }
            let votes: Vec<String> = state
                .night()
                .wolf_votes
                .iter()
                .map(|(w, t)| format!("{w} 号想刀 {t} 号"))
                .collect();
            if !votes.is_empty() {
                private_notes.push(format!("今晚狼队提刀：{}", votes.join("，")));
            }
        }
        Role::Seer => {
            for (_, target, is_wolf) in &state.night().seer_checks {
                private_notes.push(format!(
                    "查验记录：{target} 号是{}",
                    if *is_wolf { "狼人" } else { "好人" }
                ));
            }
        }
        Role::Witch => {
            private_notes.push(format!(
                "解药：{}；毒药：{}",
                if state.heal_used() {
                    "已用"
                } else {
                    "未用"
                },
                if state.poison_used() {
                    "已用"
                } else {
                    "未用"
                },
            ));
            if let Some(knife) = state.night().knife {
                private_notes.push(format!("今晚刀口：{knife} 号"));
            }
        }
        Role::Guard => {
            if let Some(last) = state.last_guard() {
                private_notes.push(format!("上一夜守了 {last} 号（不能连守）"));
            }
        }
        _ => {}
    }
    // 只喂「群里真的出现过」的公开事件：`GameEvent.text` 是法官视角文案，
    // 里面含私密事件（狼刀、查验、女巫用药）。旧实现把全部事件拼进 prompt，
    // 等于把别人的夜间信息直接塞给 AI。
    let mut public_log: Vec<String> = state
        .events()
        .iter()
        .filter(|ev| matches!(ev.visibility, Visibility::Public))
        .map(|ev| ev.text.clone())
        .filter(|text| !is_night_flow_noise(text))
        .collect();
    public_log.extend(speech_log.iter().cloned());
    // 合法性不再由 app 自己按角色猜：夜间/投票/警长全部取 core 的 legal_targets。
    // 投票阶段进一步以当前 Poll 的候选为准（Poll 会话决定候选集与是否 PK）。
    let mut legal_targets: Vec<Seat> = state.legal_targets(seat);
    if matches!(
        state.phase(),
        Phase::Voting | Phase::PkVoting | Phase::SheriffVoting
    ) {
        if let Some(candidates) = table.poll_candidates() {
            legal_targets = candidates;
        }
    }
    legal_targets.retain(|t| *t != seat);
    AiContext {
        seat,
        role: player.role,
        side: match player.role.faction() {
            Faction::Wolf => "狼人阵营",
            Faction::Good => "好人阵营",
        }
        .to_string(),
        teammates,
        private_notes,
        public_log,
        phase: state.phase(),
        day: state.day(),
        alive: alive.to_vec(),
        legal_targets,
    }
}

/// AI 是否想上警：用座位/天数做确定性哈希，狼队更积极（抢警徽），神职次之。
fn wants_badge<P: BotPort>(table: &Table<P>, seat: Seat) -> bool {
    let state = table.state();
    let Some(player) = state.player(seat) else {
        return false;
    };
    let threshold = match player.role {
        Role::Wolf => 55,
        Role::Seer | Role::Witch | Role::Guard => 45,
        _ => 30,
    };
    let mut x = (u64::from(seat) * 0x9E37_79B9_7F4A_7C15) ^ u64::from(state.day());
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    (x % 100) < threshold
}

/// 夜间流程播报里会泄漏「本夜谁动了技能」的文案。
///
/// 这些事件是 `Visibility::Public`（群里确实会看到「天黑请闭眼」），
/// 但把「守卫行动」「女巫·解药」喂进 AI 的 `public_log`，等于向所有 AI
/// 公布本夜的技能配置（G-2）。
#[must_use]
pub fn is_night_flow_noise(text: &str) -> bool {
    const NOISE: [&str; 8] = [
        "守卫行动",
        "守卫·",
        "女巫·解药",
        "女巫·毒药",
        "女巫解药",
        "女巫毒药",
        "狼人请睁眼",
        "预言家请睁眼",
    ];
    NOISE.iter().any(|needle| text.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use werewolf_ai::{Decision, MockProvider};

    fn outcome(source: DecisionSource, action: Option<&str>) -> DecisionOutcome {
        DecisionOutcome {
            decision: Decision {
                speech: None,
                vote: None,
                target: None,
                action: action.map(str::to_string),
                confidence: None,
            },
            source,
        }
    }

    #[test]
    fn witch_heal_is_only_proposed_when_core_offers_it() {
        let seat = 2;
        let fields = DecisionFields {
            vote: SeatField::Missing,
            target: SeatField::Null,
            action: ActionField::Text("heal".to_string()),
        };
        let save_legal = [
            Action::WitchHeal { seat },
            Action::Pass { seat },
            Action::Advance,
        ];
        let poison_legal = [
            Action::WitchPoison { seat, target: 3 },
            Action::Pass { seat },
            Action::Advance,
        ];
        let model = outcome(DecisionSource::Llm, Some("heal"));

        assert_eq!(
            proposed_night_action(
                seat,
                Role::Witch,
                NightStage::WitchSave,
                &model,
                &fields,
                &save_legal
            ),
            Some(Action::WitchHeal { seat })
        );
        assert_eq!(
            proposed_night_action(
                seat,
                Role::Witch,
                NightStage::WitchPoison,
                &model,
                &fields,
                &poison_legal
            ),
            None,
            "WitchPoison 阶段不能伪造 WitchHeal"
        );

        let fallback = outcome(DecisionSource::Fallback, Some("heal"));
        assert_eq!(
            proposed_night_action(
                seat,
                Role::Witch,
                NightStage::WitchPoison,
                &fallback,
                &fields,
                &poison_legal
            ),
            Some(Action::Pass { seat }),
            "回退分支无解药合法动作时必须安全跳过"
        );
    }

    #[test]
    fn decision_marks_rollback_is_limited_to_dedup_state() {
        fn assert_send<T: Send>() {}
        assert_send::<AiRunner>();
        assert_send::<DecisionMarks>();

        let mut runner = AiRunner::new(Box::new(MockProvider::new(
            std::iter::empty::<&'static str>(),
        )));
        let key = (0, 1, Phase::Night, NightStage::Wolf, 1);
        let spoke = (0, 1, Phase::Speaking, 2);
        let acted_on = (0, Phase::SheriffRun, 3);
        let voted = (0, 1, Phase::Voting, 4);
        runner.acted.insert(key);
        runner.spoke.insert(spoke);
        runner.acted_on.insert(acted_on);
        runner.voted.insert(voted);
        runner.rejected.insert(key, 1);
        let generation = runner.generation;
        let trace_seq = runner.trace_seq;

        let snapshot = runner.snapshot_marks();
        runner.acted.clear();
        runner.spoke.clear();
        runner.acted_on.clear();
        runner.voted.clear();
        runner.rejected.clear();
        runner
            .acted
            .insert((0, 2, Phase::Night, NightStage::Wolf, 2));

        runner.restore_marks(snapshot);

        assert!(runner.acted.contains(&key));
        assert!(runner.spoke.contains(&spoke));
        assert!(runner.acted_on.contains(&acted_on));
        assert!(runner.voted.contains(&voted));
        assert_eq!(runner.rejected.get(&key), Some(&1));
        assert_eq!(runner.acted.len(), 1);
        assert_eq!(runner.generation, generation);
        assert_eq!(runner.trace_seq, trace_seq);

        // 旧局快照不得清掉新局的标记。
        let old_game = runner.snapshot_marks();
        runner.begin_game("next-game");
        let new_key = runner.decision_key(1, Phase::Night, NightStage::Wolf, 1);
        runner.acted.insert(new_key);
        runner.restore_marks(old_game);
        assert!(
            runner.acted.contains(&new_key),
            "跨局旧快照回滚不应清掉新局标记"
        );
    }
}
