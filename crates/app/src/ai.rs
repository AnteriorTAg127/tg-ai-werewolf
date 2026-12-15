//! AI 玩家驱动：把 `werewolf-ai` 的决策接进主持层（`docs/PLAN.md` M4）。
//!
//! - AI 座位没有 Telegram 用户：私聊/禁言自动跳过，发言由 Bot 以「N 号：…」代发；
//! - 决策时机：夜间各自行动、轮到自己发言、投票阶段开 Poll 后一次性投票；
//! - 每个决策都留 `Trace`（两轮 prompt + 原始响应），有库就落 `ai_traces` 表。

use std::collections::BTreeSet;

use werewolf_ai::{AiContext, ChatRequest, DecisionOutcome, Engine, Provider, Trace, decision};
use werewolf_core::{Action, Faction, Phase, Role, Seat, Visibility};
use werewolf_store::Store;
use werewolf_tg::port::BotPort;
use werewolf_tg::table::Table;

/// 一次驱动最多产生的决策数（防御死循环）。
const MAX_DECISIONS_PER_DRIVE: usize = 12;

/// AI 玩家集合与它们的决策引擎。
pub struct AiRunner {
    engine: Engine<Box<dyn Provider + Send>>,
    /// 已行动标记：`(天, 阶段, 座位)`，避免同一夜/同一轮重复行动。
    acted: BTreeSet<(u32, Phase, werewolf_core::NightStage, Seat)>,
    /// 已发言标记。
    spoke: BTreeSet<(u32, Phase, Seat)>,
    /// 「一次性阶段」的幂等标记（上警 / 移交警徽），与天数无关。
    acted_on: BTreeSet<(Phase, Seat)>,
    /// 已投票标记。
    voted: BTreeSet<(u32, Phase, Seat)>,
    trace_seq: u64,
    /// `trace_seq` 所属的局：换局必须从 1 重新数，否则第 2 局的轨迹会按主键覆盖第 1 局。
    trace_game: Option<String>,
}

impl AiRunner {
    /// 用给定 provider 建一个 AI 驱动。
    #[must_use]
    pub fn new(provider: Box<dyn Provider + Send>) -> Self {
        Self {
            engine: Engine::new(provider),
            acted: BTreeSet::new(),
            spoke: BTreeSet::new(),
            acted_on: BTreeSet::new(),
            voted: BTreeSet::new(),
            trace_seq: 0,
            trace_game: None,
        }
    }

    /// 下一条轨迹的序号。
    ///
    /// `ai_traces` 主键是 `(game_id, seq)`：跨局复用同一个 seq 会**静默覆盖**上一局的
    /// 决策轨迹（`append_trace` 用的是 `INSERT OR REPLACE`）。所以换局时归零。
    fn next_trace_seq(&mut self, game_id: &str) -> u64 {
        match &self.trace_game {
            Some(current) if current == game_id => self.trace_seq += 1,
            _ => {
                self.trace_seq = 1;
                self.trace_game = Some(game_id.to_string());
            }
        }
        self.trace_seq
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
            let seq = self.next_trace_seq(game_id);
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
        speech_log: &[String],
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
        speech_log: &[String],
    ) -> bool {
        let state = table.state();
        let day = state.day();
        let phase = state.phase();
        let alive = state.alive_seats();
        let stage = state.night_stage();
        let ai_seats: Vec<Seat> = table
            .ai_seats()
            .iter()
            .copied()
            .filter(|s| alive.contains(s))
            .collect();
        let Some(seat) = ai_seats
            .into_iter()
            .find(|s| !self.acted.contains(&(day, phase, stage, *s)))
        else {
            return false;
        };
        let Some(player) = table.state().player(seat) else {
            return false;
        };
        let role = player.role;
        // 夜内已改为严格顺序（守卫→狼→预言家→女巫解药→女巫毒药）：
        // 只有轮到自己那一段才行动，避免在别的段里被核心拒绝后“永久已行动”。
        let mine = match role {
            werewolf_core::Role::Guard => matches!(stage, werewolf_core::NightStage::Guard),
            werewolf_core::Role::Wolf => matches!(stage, werewolf_core::NightStage::Wolf),
            werewolf_core::Role::Seer => matches!(stage, werewolf_core::NightStage::Seer),
            werewolf_core::Role::Witch => matches!(
                stage,
                werewolf_core::NightStage::WitchSave | werewolf_core::NightStage::WitchPoison
            ),
            _ => false,
        };
        if !mine {
            return false;
        }
        let ctx = build_context(table, seat, speech_log, &alive);
        let (outcome, trace) = self.engine.decide(&ctx);
        let action = self.pick_action(table, seat, role, stage, &outcome);
        self.record_trace(store, game_id, seat, &trace, &outcome);
        // 幂等标记必须在动作**成功之后**才落：核心可能因为阶段竞态拒绝
        // （例如本段刚好被计时器推走），那时插标就等于「这个座位当夜永远不出手」，
        // 整局会卡在等他行动上。失败就留在待办里，下一次 drive 再试。
        match action {
            Some(action) => {
                tracing::info!(seat, ?role, "AI 夜间行动");
                if let Err(err) = table.act(Some(seat), action) {
                    tracing::warn!(seat, ?role, error = err.zh(), "AI 夜间行动被拒，留待重试");
                    return false;
                }
                self.acted.insert((day, phase, stage, seat));
            }
            None => {
                tracing::debug!(seat, ?role, "AI 夜间不行动");
                self.acted.insert((day, phase, stage, seat));
            }
        }
        true
    }

    fn speech<P: BotPort>(
        &mut self,
        table: &mut Table<P>,
        store: Option<&Store>,
        game_id: &str,
        speech_log: &[String],
    ) -> bool {
        let state = table.state();
        let day = state.day();
        let phase = state.phase();
        let Some(speaker) = state.speaker() else {
            return false;
        };
        if !table.is_ai(speaker) || self.spoke.contains(&(day, phase, speaker)) {
            return false;
        }
        let alive = state.alive_seats();
        let ctx = build_context(table, speaker, speech_log, &alive);
        let (outcome, trace) = self.engine.decide(&ctx);
        let text = outcome
            .decision
            .speech
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("{} 号发言：本轮先过。", speaker));
        self.record_trace(store, game_id, speaker, &trace, &outcome);
        self.spoke.insert((day, phase, speaker));
        table.say_as(speaker, &text);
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
        speech_log: &[String],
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
        let alive = state.alive_seats();
        let voters: Vec<Seat> = table
            .ai_seats()
            .iter()
            .copied()
            .filter(|s| alive.contains(s))
            .filter(|s| !self.voted.contains(&(day, phase, *s)))
            .collect();
        let Some(seat) = voters.into_iter().next() else {
            return false;
        };
        let ctx = build_context(table, seat, speech_log, &alive);
        let (outcome, trace) = self.engine.decide(&ctx);
        let target = outcome
            .decision
            .vote
            .or(outcome.decision.target)
            .or_else(|| {
                outcome
                    .decision
                    .action
                    .as_ref()
                    .and_then(|a| a.parse().ok())
            })
            .filter(|t| candidates.contains(t) && *t != seat);
        self.record_trace(store, game_id, seat, &trace, &outcome);
        if let Some(target) = target {
            if let Some(index) = candidates.iter().position(|c| *c == target) {
                let accepted = table.record_poll_answer_seat(seat, &[index]);
                if accepted {
                    self.voted.insert((day, phase, seat));
                    tracing::info!(seat, target, "AI 投票");
                    return true;
                }
                // 投票被拒（阶段已变/票箱已关）：不插标，等下一次驱动重试。
                tracing::warn!(seat, target, "AI 投票被拒，留待重试");
                return false;
            }
        }
        // 不投 = 弃票，也视为已决定。
        self.voted.insert((day, phase, seat));
        tracing::info!(seat, "AI 弃票");
        true
    }

    /// 上警阶段：AI 按角色权重决定是否上警（确定性哈希，可复现）。
    fn sheriff_run<P: BotPort>(&mut self, table: &mut Table<P>) -> bool {
        let alive = table.state().alive_seats();
        let running = table.state().sheriff_candidates().to_vec();
        let Some(seat) = table.ai_seats().iter().copied().find(|s| {
            alive.contains(s)
                && !running.contains(s)
                && !self.acted_on.contains(&(Phase::SheriffRun, *s))
                && wants_badge(table, *s)
        }) else {
            return false;
        };
        tracing::info!(seat, "AI 上警");
        if let Err(err) = table.act(Some(seat), Action::SheriffRun { seat, run: true }) {
            tracing::warn!(seat, error = err.zh(), "AI 上警被拒");
            return false;
        }
        self.acted_on.insert((Phase::SheriffRun, seat));
        true
    }

    /// 死亡警长为 AI 时：把警徽交给第一个存活的其他玩家（没有就撕毁）。
    fn badge<P: BotPort>(&mut self, table: &mut Table<P>) -> bool {
        let Some(from) = table.state().pending_badge() else {
            return false;
        };
        if !table.is_ai(from) {
            return false;
        }
        // 配置开了「自动移交」就交给核心处理，AI 不要再抢一次（否则每次
        // `progress_hooks` 都会白烧一次调用）。
        if table.state().sheriff_badge_auto() {
            return false;
        }
        if self.acted_on.contains(&(Phase::Badge, from)) {
            return false;
        }
        let alive = table.state().alive_seats();
        let to = alive.iter().copied().find(|t| *t != from);
        tracing::info!(from, ?to, "AI 移交警徽");
        if let Err(err) = table.act(Some(from), Action::BadgeTransfer { from, to }) {
            tracing::warn!(from, error = err.zh(), "AI 移交警徽被拒");
            return false;
        }
        self.acted_on.insert((Phase::Badge, from));
        true
    }

    fn pick_action<P: BotPort>(
        &self,
        table: &Table<P>,
        seat: Seat,
        role: Role,
        stage: werewolf_core::NightStage,
        outcome: &DecisionOutcome,
    ) -> Option<Action> {
        let alive = table.state().alive_seats();
        let target = outcome
            .decision
            .target
            .or(outcome.decision.vote)
            .filter(|t| alive.contains(t));
        match role {
            Role::Wolf => Some(Action::WolfKill {
                seat,
                target: target.or_else(|| {
                    alive
                        .iter()
                        .copied()
                        .find(|t| !is_teammate(table, seat, *t))
                }),
            }),
            Role::Seer => {
                let t = target.filter(|t| *t != seat).or_else(|| {
                    alive.iter().copied().find(|t| {
                        *t != seat
                            && !table
                                .state()
                                .night()
                                .seer_checks
                                .iter()
                                .any(|(_, x, _)| x == t)
                    })
                })?;
                Some(Action::SeerCheck { seat, target: t })
            }
            Role::Witch => {
                // 夜段是顺序推进的：`WitchSave` 段只接受解药，`WitchPoison` 段只接受毒药。
                // 旧实现只看模型给的 action，一旦模型（或回退）说 "skip"，这段就被跳过，
                // 女巫整夜沉默、解药永远用不出去。
                let wants = match stage {
                    werewolf_core::NightStage::WitchSave => "heal",
                    werewolf_core::NightStage::WitchPoison => "poison",
                    _ => "skip",
                };
                let action = outcome.decision.action.as_deref().unwrap_or(wants);
                if stage == werewolf_core::NightStage::WitchSave
                    && action != "heal"
                    && !table.state().heal_used()
                    && table.state().night().knife.is_some()
                {
                    // 本段唯一合法动作就是救人：模型没给 target 也要救。
                    return Some(Action::WitchHeal { seat });
                }
                if action == "heal" && !table.state().heal_used() {
                    Some(Action::WitchHeal { seat })
                } else if action == "poison" && !table.state().poison_used() {
                    target.map(|t| Action::WitchPoison { seat, target: t })
                } else {
                    None
                }
            }
            Role::Guard => {
                let t = target
                    .filter(|t| Some(*t) != table.state().last_guard())
                    .or_else(|| {
                        alive
                            .iter()
                            .copied()
                            .find(|t| Some(*t) != table.state().last_guard())
                    })?;
                Some(Action::GuardProtect { seat, target: t })
            }
            Role::Villager | Role::Hunter | Role::Idiot => None,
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
        let seq = self.next_trace_seq(game_id);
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
        .collect();
    public_log.extend(speech_log.iter().cloned());
    let legal_targets = if state.phase() == Phase::SheriffVoting {
        state
            .sheriff_candidates()
            .iter()
            .copied()
            .filter(|t| *t != seat)
            .collect()
    } else {
        match player.role {
            Role::Wolf => alive.iter().copied().filter(|t| *t != seat).collect(),
            Role::Seer | Role::Guard => alive.iter().copied().filter(|t| *t != seat).collect(),
            Role::Witch => alive.to_vec(),
            _ => alive.to_vec(),
        }
    };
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
