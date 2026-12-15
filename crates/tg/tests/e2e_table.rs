//! M2 验收：mock Bot API 端到端跑完 9 人局，断言禁言调用序列与次数、消息路由、
//! 未入座群友零打扰（`docs/PLAN.md` M2 / `docs/TESTVECTORS.md` §6）。

use werewolf_core::{Action, Phase, Role, Seat, board::by_id};
use werewolf_tg::commands::CommandOutcome;
use werewolf_tg::{
    AdminPlayerPolicy, BotPort, ChatId, HandleMessage, MessageId, PollId, Table, UserId,
};

const CHAT: ChatId = -100_777;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Text(ChatId, String),
    Private(UserId, String),
    Restrict(UserId, bool),
    Delete(ChatId, MessageId),
    Poll(String),
    StopPoll(PollId),
}

#[derive(Default)]
struct RecordingBot {
    calls: Vec<Call>,
    fail_private: bool,
}

impl BotPort for RecordingBot {
    fn send_text(&mut self, chat: ChatId, text: &str) -> Option<MessageId> {
        self.calls.push(Call::Text(chat, text.to_string()));
        Some(self.calls.len() as MessageId)
    }
    fn send_private(&mut self, user: UserId, text: &str) -> bool {
        let ok = !self.fail_private;
        self.calls.push(Call::Private(user, text.to_string()));
        ok
    }
    fn restrict_text(&mut self, _chat: ChatId, user: UserId, can_speak: bool) -> bool {
        self.calls.push(Call::Restrict(user, can_speak));
        true
    }
    fn delete_message(&mut self, chat: ChatId, message_id: MessageId) {
        self.calls.push(Call::Delete(chat, message_id));
    }
    fn create_poll(
        &mut self,
        _chat: ChatId,
        question: &str,
        _options: &[String],
    ) -> werewolf_tg::PollId {
        self.calls.push(Call::Poll(question.to_string()));
        1
    }
    fn stop_poll(&mut self, _chat: ChatId, poll_id: PollId) {
        self.calls.push(Call::StopPoll(poll_id));
    }
}

fn user_of(seat: Seat) -> UserId {
    1000 + UserId::from(seat)
}

fn table() -> Table<RecordingBot> {
    let mut table = Table::new(
        by_id("nine").expect("nine 板子"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    for seat in 1..=9 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.start(7).expect("开局");
    table
}

fn alive_with_role(table: &Table<RecordingBot>, role: Role) -> Vec<Seat> {
    table
        .state()
        .players()
        .iter()
        .filter(|p| p.alive && p.role == role)
        .map(|p| p.seat)
        .collect()
}

fn restrict_of(bot: &RecordingBot, user: UserId) -> Vec<bool> {
    bot.calls
        .iter()
        .filter_map(|c| match c {
            Call::Restrict(u, allowed) if *u == user => Some(*allowed),
            _ => None,
        })
        .collect()
}

#[test]
fn night_silences_every_seated_player_once() {
    let table = table();
    let bot = table.port();
    assert_eq!(table.state().phase(), Phase::Night);
    let restricted: Vec<UserId> = bot
        .calls
        .iter()
        .filter_map(|c| match c {
            Call::Restrict(u, false) => Some(*u),
            _ => None,
        })
        .collect();
    assert_eq!(restricted.len(), 9, "开局入夜：9 名玩家各禁言一次");
    for seat in 1..=9 {
        assert_eq!(
            restrict_of(bot, user_of(seat)),
            vec![false],
            "每位玩家恰好被限制一次"
        );
    }
    // 群里能看到天黑播报，但看不到任何夜间私密信息。
    assert!(
        bot.calls
            .iter()
            .any(|c| matches!(c, Call::Text(_, t) if t.contains("天黑")))
    );
    assert!(
        !bot.calls
            .iter()
            .any(|c| matches!(c, Call::Text(_, t) if t.contains("查验"))),
        "查验结果只能进私聊"
    );
}

#[test]
fn speaking_unmutes_one_and_revokes_after_turn() {
    let mut table = table();
    // 平安夜 → 白天发言。
    table.act(None, Action::Advance).expect("结算");
    while table.state().phase() != Phase::Speaking {
        table.act(None, Action::Advance).expect("推进");
    }
    let first = table.speaker().expect("发言者");
    assert_eq!(restrict_of(table.port(), user_of(first)), vec![false, true]);

    // 非发言者发言：删除 + 私聊提醒。
    let other = (1..=9).find(|s| *s != first).expect("其他人");
    let verdict = table.on_group_message(user_of(other), 4242);
    assert_eq!(verdict, HandleMessage::Muted { warnings: 1 });
    assert!(table.port().calls.contains(&Call::Delete(CHAT, 4242)));
    assert!(
        table.port().calls.iter().any(
            |c| matches!(c, Call::Private(u, t) if *u == user_of(other) && t.contains("撤回"))
        )
    );

    // 发言人配额 3 条：第 4 条被删。
    for expected in [2u8, 1, 0] {
        assert_eq!(
            table.on_group_message(user_of(first), 1),
            HandleMessage::Allowed {
                remaining: Some(expected)
            }
        );
    }
    assert_eq!(
        table.on_group_message(user_of(first), 9),
        HandleMessage::QuotaExhausted
    );

    // 换人：旧人收回、新人放行。
    table.act(None, Action::Advance).expect("下一人");
    let second = table.speaker().expect("下一位");
    let old = restrict_of(table.port(), user_of(first));
    assert_eq!(old.last(), Some(&false), "上一发言人被重新禁言");
    assert_eq!(
        restrict_of(table.port(), user_of(second)).last(),
        Some(&true)
    );
}

#[test]
fn allow_abstain_off_refuses_empty_vote() {
    let mut table = table();
    table.set_allow_abstain(false);
    while table.state().phase() != Phase::Voting {
        table.act(None, Action::Advance).expect("推进到投票");
    }
    match table.run_command(user_of(2), false, "/vote") {
        CommandOutcome::Refused(text) => assert!(text.contains("不允许弃票"), "实际：{text}"),
        other => panic!("{other:?}"),
    }
    // 正常投别人仍可行。
    match table.run_command(user_of(2), false, "/vote 3") {
        CommandOutcome::Ok(text) => assert!(text.contains("3 号")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn enforce_delete_off_keeps_messages_but_still_warns() {
    let mut table = table();
    table.set_enforce_delete(false);
    table.act(None, Action::Advance).expect("结算");
    while table.state().phase() != Phase::Speaking {
        table.act(None, Action::Advance).expect("推进");
    }
    let first = table.speaker().expect("发言者");
    let other = (1..=9).find(|s| *s != first).expect("其他人");

    // 非发言者：不撤回，但照样私聊提醒（不说“已撤回”）。
    let calls_before = table.port().calls.len();
    assert_eq!(
        table.on_group_message(user_of(other), 4242),
        HandleMessage::Muted { warnings: 1 }
    );
    let new_calls = &table.port().calls[calls_before..];
    assert!(
        !new_calls.iter().any(|c| matches!(c, Call::Delete(_, 4242))),
        "enforce_delete=false 时不该删消息"
    );
    assert!(new_calls.iter().any(|c| matches!(
        c,
        Call::Private(u, t) if *u == user_of(other) && t.contains("还没轮到") && !t.contains("撤回")
    )));

    // 发言配额：第 4 条不删，只私聊提示。
    for _ in 0..3 {
        let _ = table.on_group_message(user_of(first), 1);
    }
    let calls_before = table.port().calls.len();
    assert_eq!(
        table.on_group_message(user_of(first), 9),
        HandleMessage::QuotaExhausted
    );
    let new_calls = &table.port().calls[calls_before..];
    assert!(
        !new_calls.iter().any(|c| matches!(c, Call::Delete(_, 9))),
        "配额超限也不该删消息"
    );
    assert!(new_calls.iter().any(|c| matches!(
        c,
        Call::Private(u, t) if *u == user_of(first) && t.contains("用完") && !t.contains("撤回")
    )));
}

#[test]
fn unseated_members_are_never_touched() {
    let mut table = table();
    let stranger: UserId = 99_999;
    assert_eq!(
        table.on_group_message(stranger, 1),
        HandleMessage::Allowed { remaining: None }
    );
    // 走一整局也不会出现针对陌生人的任何操作。
    let mut guard = 0;
    while table.state().result().is_none() && guard < 100 {
        guard += 1;
        let phase = table.state().phase();
        if phase == Phase::Night {
            if let (Some(&wolf), Some(victim)) = (
                alive_with_role(&table, Role::Wolf).first(),
                alive_with_role(&table, Role::Villager).first(),
            ) {
                let _ = table.act(
                    None,
                    Action::WolfKill {
                        seat: wolf,
                        target: Some(*victim),
                    },
                );
            }
        }
        if table.state().pending_hunter().is_some() {
            let hunter = table.state().pending_hunter().expect("hunter");
            let _ = table.act(
                None,
                Action::HunterShoot {
                    seat: hunter,
                    target: None,
                },
            );
        } else {
            let _ = table.act(None, Action::Advance);
        }
    }
    assert!(
        table
            .port()
            .calls
            .iter()
            .all(|c| !matches!(c, Call::Restrict(u, _) if *u == stranger)),
        "未入座群友的权限不得被修改"
    );
}

#[test]
fn second_round_can_start_after_finish() {
    let mut table = table();
    let mut guard = 0;
    while table.state().result().is_none() && guard < 100 {
        guard += 1;
        let phase = table.state().phase();
        if phase == Phase::Night {
            if let (Some(&wolf), Some(victim)) = (
                alive_with_role(&table, Role::Wolf).first(),
                alive_with_role(&table, Role::Villager).first(),
            ) {
                let _ = table.act(
                    None,
                    Action::WolfKill {
                        seat: wolf,
                        target: Some(*victim),
                    },
                );
            }
        }
        if table.state().pending_hunter().is_some() {
            let hunter = table.state().pending_hunter().expect("hunter");
            let _ = table.act(
                None,
                Action::HunterShoot {
                    seat: hunter,
                    target: None,
                },
            );
        } else {
            let _ = table.act(None, Action::Advance);
        }
    }
    assert_eq!(table.state().phase(), Phase::Finished, "先要打完一局");
    // 原班人马再来一局：座位保留、状态重置、可以再次开局。
    table.start(11).expect("终局后应能再开一局");
    assert_ne!(table.state().phase(), Phase::Finished);
    assert!(table.state().result().is_none());
    assert_eq!(table.state().phase(), Phase::Night);
    assert_eq!(table.users().len(), 9, "座位应保留");
}

#[test]
fn second_round_keeps_ai_seats() {
    // 人类 1..=5 + 4 个 AI，打完一局后再开一局，AI 座位不能丢（否则 NotEnoughPlayers）。
    let mut table = Table::new(
        by_id("nine").expect("nine 板子"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    for seat in 1..=5 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.fill_with_ai(4).expect("AI 补位");
    table.set_max_messages(3);
    table.start(7).expect("开局");
    let mut guard = 0;
    while table.state().result().is_none() && guard < 100 {
        guard += 1;
        if table.state().phase() == Phase::Night {
            if let (Some(&wolf), Some(victim)) = (
                alive_with_role(&table, Role::Wolf).first(),
                alive_with_role(&table, Role::Villager).first(),
            ) {
                let _ = table.act(
                    None,
                    Action::WolfKill {
                        seat: wolf,
                        target: Some(*victim),
                    },
                );
            }
        }
        if table.state().pending_hunter().is_some() {
            let hunter = table.state().pending_hunter().expect("hunter");
            let _ = table.act(
                None,
                Action::HunterShoot {
                    seat: hunter,
                    target: None,
                },
            );
        } else {
            let _ = table.act(None, Action::Advance);
        }
    }
    assert_eq!(table.state().phase(), Phase::Finished);
    let admin = user_of(1);
    assert!(
        matches!(
            table.run_command(admin, true, "/start"),
            CommandOutcome::Ok(_)
        ),
        "终局后 /start 命令必须能开第二局"
    );
    assert_eq!(table.state().phase(), Phase::Night);
    assert_eq!(table.state().players().len(), 9);
}

#[test]
fn finished_keeps_everyone_muted() {
    let mut table = table();
    let mut guard = 0;
    while table.state().result().is_none() && guard < 100 {
        guard += 1;
        if table.state().phase() == Phase::Night {
            if let (Some(&wolf), Some(victim)) = (
                alive_with_role(&table, Role::Wolf).first(),
                alive_with_role(&table, Role::Villager).first(),
            ) {
                let _ = table.act(
                    None,
                    Action::WolfKill {
                        seat: wolf,
                        target: Some(*victim),
                    },
                );
            }
        }
        let _ = table.act(None, Action::Advance);
    }
    assert!(table.state().result().is_some(), "整局必须打完");
    // 「默认禁言」是产品前提：局终不会把玩家放开，需要管理员显式 /unlock-all。
    for seat in 1..=9 {
        let calls = restrict_of(table.port(), user_of(seat));
        assert_eq!(calls.last(), Some(&false), "{seat} 号局终必须保持禁言");
    }
}

#[test]
fn private_events_go_only_to_the_owner() {
    let mut table = table();
    let seer = table
        .state()
        .players()
        .iter()
        .find(|p| p.role == Role::Seer)
        .expect("预言家")
        .seat;
    let target = (1..=9).find(|s| *s != seer).expect("目标");
    let mut guard = 0;
    while table.state().night_stage() != werewolf_core::NightStage::Seer {
        table.act(None, Action::Advance).expect("夜段推进");
        guard += 1;
        assert!(guard < 10, "夜段推进卡住");
    }
    table
        .act(None, Action::SeerCheck { seat: seer, target })
        .expect("查验");
    let bot = table.port();
    let seer_msgs: Vec<&Call> = bot
        .calls
        .iter()
        .filter(
            |c| matches!(c, Call::Private(u, t) if *u == user_of(seer) && t.contains("查验结果")),
        )
        .collect();
    assert_eq!(seer_msgs.len(), 1, "预言家收到一条查验私聊");
    assert!(
        !bot.calls.iter().any(
            |c| matches!(c, Call::Private(u, t) if *u != user_of(seer) && t.contains("查验结果"))
        ),
        "查验结果不得发给别人"
    );
}

#[test]
fn poll_vote_exiles_top_target_and_stops_poll() {
    let mut table = table();
    // 平安夜 → 跳过遗言/发言 → 投票阶段。
    while table.state().phase() != Phase::Voting {
        table.act(None, Action::Advance).expect("推进到投票");
    }
    let (poll_id, plan) = table.open_poll().expect("投票阶段能开 Poll");
    assert!(plan.question().contains("放逐投票"));
    assert_eq!(plan.seats().len(), 9);
    let target_index = plan.seats().iter().position(|s| *s == 3).expect("3 号候选");
    let target = plan.seats()[target_index];

    // 1/2/4 号投给 3 号（不能自投）；5 号撤票；越界选项被拒。
    for seat in [1, 2, 4] {
        assert!(table.record_poll_answer(user_of(seat), &[target_index]));
    }
    assert!(table.record_poll_answer(user_of(5), &[]));
    assert!(!table.record_poll_answer(user_of(5), &[99]), "越界选项被拒");

    table.close_poll().expect("结算");
    assert!(
        table.port().calls.contains(&Call::StopPoll(poll_id)),
        "Poll 必须被关闭"
    );
    assert!(
        table
            .port()
            .calls
            .iter()
            .any(|c| matches!(c, Call::Poll(q) if q.contains("放逐投票"))),
        "群里能看到 Poll"
    );
    let exiled = table
        .state()
        .players()
        .iter()
        .find(|p| p.seat == target)
        .expect("目标玩家");
    assert!(
        !exiled.alive || exiled.idiot_revealed,
        "3 号应被放逐（白痴则翻牌）"
    );
}

#[test]
fn poll_is_rejected_outside_voting_phase() {
    let mut table = table();
    assert!(table.state().phase() != Phase::Voting);
    assert!(table.open_poll().is_none(), "夜里不能开投票");
    assert!(!table.record_poll_answer(1001, &[0]));
    assert!(table.close_poll().is_err());
}

#[test]
fn commands_respect_permissions_and_reply_in_private() {
    use werewolf_tg::{AdminPlayerPolicy, CommandOutcome};

    let mut table = Table::new(
        by_id("nine").expect("nine 板子"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    // 管理员默认不能入座；普通玩家按先来后到拿空位。
    assert!(matches!(
        table.run_command(1, true, "/join"),
        CommandOutcome::Refused(_)
    ));
    table.set_admin_policy(AdminPlayerPolicy::Allow);
    assert_eq!(
        table.run_command(1, true, "/join 5"),
        CommandOutcome::Ok("已入座 5 号。".to_string())
    );
    assert!(matches!(
        table.run_command(2, false, "/join 5"),
        CommandOutcome::Refused(_)
    ));
    assert!(matches!(
        table.run_command(2, false, "/join 13"),
        CommandOutcome::Refused(_)
    ));

    // 只有管理员能开局；开完局入座被拒。
    assert!(matches!(
        table.run_command(3, false, "/start"),
        CommandOutcome::Refused(_)
    ));
    assert!(
        matches!(
            table.run_command(1, true, "/start"),
            CommandOutcome::Refused(_)
        ),
        "人数不足不能开局"
    );
    for (user, seat) in [(2, 2), (3, 3), (4, 4), (5, 1), (6, 6), (7, 7), (8, 8)] {
        assert!(matches!(
            table.run_command(user, false, &format!("/join {seat}")),
            CommandOutcome::Ok(_)
        ));
    }
    // 8/9：差一人时非管理员不能开。
    assert!(matches!(
        table.run_command(2, false, "/start"),
        CommandOutcome::Refused(_)
    ));
    assert!(matches!(
        table.run_command(9, false, "/join 9"),
        CommandOutcome::Ok(_)
    ));
    // 9/9 满员：非管理员也能开（管理員不在线不阻塞）。
    assert!(matches!(
        table.run_command(2, false, "/start"),
        CommandOutcome::Ok(_)
    ));
    assert!(matches!(
        table.run_command(11, false, "/join"),
        CommandOutcome::Refused(_)
    ));

    // 状态与未知命令。
    match table.run_command(2, false, "/status") {
        CommandOutcome::Ok(text) => {
            assert!(text.contains("阶段") && text.contains("5 号") && text.contains("警长"))
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        table.run_command(2, false, "随便聊天"),
        CommandOutcome::Ignore
    );

    // 所有回复都走私聊，群里没有被命令回复污染。
    let public_replies = table
        .port()
        .calls
        .iter()
        .filter(|c| matches!(c, Call::Text(_, t) if t.contains("已入座") || t.contains("可用命令")))
        .count();
    assert_eq!(public_replies, 0);
}

#[test]
fn demo_command_seats_ai_and_starts() {
    let mut table = Table::new(
        by_id("nine").expect("nine"),
        3,
        -600,
        RecordingBot::default(),
    );
    // 默认关闭演示局。
    assert!(matches!(
        table.run_command(1, true, "/werewolf demo"),
        CommandOutcome::Refused(_)
    ));
    table.set_demo_allowed(true);
    // 非管理员不行。
    assert!(matches!(
        table.run_command(2, false, "/demo"),
        CommandOutcome::Refused(_)
    ));
    assert!(matches!(
        table.run_command(1, true, "/werewolf demo"),
        CommandOutcome::Ok(_)
    ));
    assert_eq!(
        table.state().phase(),
        Phase::Night,
        "演示局应直接开局（进入第一夜）"
    );
    assert_eq!(table.ai_seats().len(), 9, "九个空位全部由 AI 补");
    // 大厅之外再开演示局被拒。
    assert!(matches!(
        table.run_command(1, true, "/demo"),
        CommandOutcome::Refused(_)
    ));
}

#[test]
fn fill_with_ai_respects_max_fill() {
    let mut table = Table::new(
        by_id("nine").expect("nine"),
        3,
        -601,
        RecordingBot::default(),
    );
    assert_eq!(table.fill_with_ai(4).expect("fill"), 4);
    assert_eq!(table.ai_seats().len(), 4);
    assert_eq!(table.fill_with_ai(0).expect("fill"), 0);
    assert!(table.fill_with_ai(usize::MAX).expect("fill") >= 5);
}

#[test]
fn doctor_probes_capabilities_and_replies_privately() {
    let mut table = Table::new(by_id("six").expect("six"), 5, -650, RecordingBot::default());
    assert!(matches!(
        table.run_command(2, false, "/doctor"),
        CommandOutcome::Refused(_)
    ));
    // 管理员入座后再自检：走「禁言往返」分支。
    assert!(matches!(
        table.run_command(1, false, "/join"),
        CommandOutcome::Ok(_)
    ));
    let outcome = table.run_command(1, true, "/doctor");
    assert!(matches!(outcome, CommandOutcome::Ok(_)), "{outcome:?}");
    let calls = table.port().calls.clone();
    assert!(
        calls
            .iter()
            .any(|c| matches!(c, Call::Delete(chat, _) if *chat == -650)),
        "应发探针并撤回：{calls:?}"
    );
    assert!(
        calls.iter().any(|c| matches!(c, Call::Poll(_))),
        "应创建投票：{calls:?}"
    );
    assert!(
        calls.iter().any(|c| matches!(c, Call::StopPoll(_))),
        "应关闭投票：{calls:?}"
    );
    assert!(
        calls.iter().any(|c| matches!(c, Call::Restrict(_, false)))
            && calls.iter().any(|c| matches!(c, Call::Restrict(_, true))),
        "自检要发起一次禁言/解禁往返"
    );
    assert!(
        calls
            .iter()
            .any(|c| matches!(c, Call::Private(1, t) if t.contains("权限自检"))),
        "详细结果应私聊管理员：{calls:?}"
    );
}

#[test]
fn unlock_all_releases_everyone_and_is_admin_only() {
    let mut table = Table::new(by_id("six").expect("six"), 7, -700, RecordingBot::default());
    for user in 1..=6 {
        assert!(matches!(
            table.run_command(user, false, "/join"),
            CommandOutcome::Ok(_)
        ));
    }
    assert!(matches!(
        table.run_command(99, true, "/start"),
        CommandOutcome::Ok(_)
    ));
    // 进入夜晚后全员被禁言。
    let muted: std::collections::BTreeSet<i64> = table
        .port()
        .calls
        .iter()
        .filter_map(|c| match c {
            Call::Restrict(u, false) => Some(*u),
            _ => None,
        })
        .collect();
    assert_eq!(
        muted.len(),
        6,
        "开局夜间应禁言 6 人：{:?}",
        table.port().calls
    );
    // 非管理员不能解禁。
    assert!(matches!(
        table.run_command(1, false, "/unlock-all"),
        CommandOutcome::Refused(_)
    ));
    let before = table.port().calls.len();
    assert!(matches!(
        table.run_command(1, true, "/unlock-all"),
        CommandOutcome::Ok(_)
    ));
    let released = table.port().calls[before..]
        .iter()
        .filter(|c| matches!(c, Call::Restrict(_, true)))
        .count();
    assert_eq!(
        released,
        6,
        "应解禁 6 人：{:?}",
        &table.port().calls[before..]
    );
    // 幂等：再解禁一次不再有调用。
    let before = table.port().calls.len();
    let _ = table.run_command(1, true, "/unlock-all");
    let extra_restrict = table.port().calls[before..]
        .iter()
        .filter(|c| matches!(c, Call::Restrict(_, _)))
        .count();
    assert_eq!(extra_restrict, 0, "无人在禁言时不应重复调用");
}

#[test]
fn non_admin_can_start_only_when_lobby_full() {
    let mut table = Table::new(
        by_id("six").expect("six 板子"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    for seat in 1..=5 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    let refused = table.run_command(user_of(1), false, "/start");
    assert!(
        matches!(refused, CommandOutcome::Refused(_)),
        "5/6 人时非管理员不能开：{refused:?}"
    );
    assert_eq!(table.state().phase(), Phase::Lobby);

    table.seat(6, user_of(6)).expect("第 6 人");
    let ok = table.run_command(user_of(1), false, "/start");
    assert!(
        matches!(ok, CommandOutcome::Ok(_)),
        "满员后非管理员可开：{ok:?}"
    );
    assert_ne!(table.state().phase(), Phase::Lobby, "确实开局了");
}

#[test]
fn night_commands_check_role_and_report_reason() {
    let mut table = table(); // 9 人局，已入夜
    let wolves = alive_with_role(&table, Role::Wolf);
    let wolf = wolves[0];
    let villagers = alive_with_role(&table, Role::Villager);
    let villager = villagers[0];

    // 平民 /kill → 拒绝（WrongRole）
    let refused = table.run_command(user_of(villager), false, &format!("/kill {wolf}"));
    assert!(
        matches!(&refused, CommandOutcome::Refused(reason) if reason.contains("身份")),
        "{refused:?}"
    );

    // 狼 /kill 平民 → 记录
    let ok = table.run_command(user_of(wolf), false, &format!("/kill {villager}"));
    assert!(matches!(ok, CommandOutcome::Ok(_)), "{ok:?}");
    let state = table.state();
    assert_eq!(
        state.history().last(),
        Some(&Action::WolfKill {
            seat: wolf,
            target: Some(villager)
        }),
        "刀口应入库"
    );

    // 预言家 /check 狼 → 记录
    let seer = alive_with_role(&table, Role::Seer)[0];
    let ok = table.run_command(user_of(seer), false, &format!("/check {wolf}"));
    assert!(matches!(ok, CommandOutcome::Ok(_)), "{ok:?}");
}

#[test]
fn my_role_goes_private_and_end_advances_only_current_speaker() {
    let mut table = table();
    // 入夜 → 空过夜段 → 天亮 → 发言；拿到第一位发言者。
    let mut guard = 0;
    while table.state().phase() == Phase::Night {
        table.advance().expect("夜段推进");
        guard += 1;
        assert!(guard < 10, "夜段推进卡住");
    }
    assert_eq!(table.state().phase(), Phase::Speaking);
    let speaker = table.speaker().expect("有发言者");
    let other = (1..=9).find(|s| *s != speaker).expect("另有其人");

    // 非发言者 /end → 拒绝
    let refused = table.run_command(user_of(other), false, "/end");
    assert!(matches!(refused, CommandOutcome::Refused(_)), "{refused:?}");
    assert_eq!(table.speaker(), Some(speaker), "未被越权推进");

    // 当前发言者 /end → 交给下一位
    let ok = table.run_command(user_of(speaker), false, "/end");
    assert!(matches!(ok, CommandOutcome::Ok(_)), "{ok:?}");
    assert_ne!(table.speaker(), Some(speaker), "已换人");

    // /my 只私聊本人
    let before = table.port().calls.len();
    let _ = table.run_command(user_of(speaker), false, "/my");
    match &table.port().calls[before] {
        Call::Private(u, text) => {
            assert_eq!(*u, user_of(speaker));
            assert!(text.contains("身份"), "{text}");
        }
        other => panic!("期望私聊，得到 {other:?}"),
    }
}

#[test]
fn admin_player_under_allow_policy_is_never_restricted() {
    let port = RecordingBot::default();
    let mut table = Table::new(werewolf_core::by_id("six").expect("六人板"), 99, -100, port);
    table.set_admin_policy(AdminPlayerPolicy::Allow);
    let admin_user = 999_i64;
    table.run_command(admin_user, true, "/join 1");
    for seat in 2..=6 {
        table.run_command(100 + i64::from(seat), false, &format!("/join {seat}"));
    }
    let outcome = table.run_command(admin_user, true, "/start");
    assert!(matches!(outcome, CommandOutcome::Ok(_)), "{outcome:?}");
    let calls = &table.port().calls;
    let restricted_admin = calls
        .iter()
        .any(|call| matches!(call, Call::Restrict(u, false) if *u == admin_user));
    assert!(!restricted_admin, "管理员不应被尝试禁言");
    let restricted_other = calls
        .iter()
        .any(|call| matches!(call, Call::Restrict(u, false) if *u != admin_user));
    assert!(restricted_other, "普通玩家应被禁言");
}

#[test]
fn pk_disabled_tie_goes_straight_to_night() {
    let mut table = table();
    table.set_pk_enabled(false);
    while table.state().phase() != Phase::Voting {
        table.act(None, Action::Advance).expect("推进到投票");
    }
    for seat in 1..=4 {
        table
            .act(
                None,
                Action::Vote {
                    seat,
                    target: Some(6),
                },
            )
            .expect("投票");
    }
    for seat in [5, 6, 8, 9] {
        table
            .act(
                None,
                Action::Vote {
                    seat,
                    target: Some(7),
                },
            )
            .expect("投票");
    }
    table.act(None, Action::Advance).expect("开票");
    assert_eq!(table.state().phase(), Phase::Night, "PK 关闭时平票直接入夜");
    assert!(
        table
            .port()
            .calls
            .iter()
            .any(|c| matches!(c, Call::Text(_, t) if t.contains("PK 关闭"))),
        "群里播报平票无人出局"
    );
}

#[test]
fn guard_rules_from_config_are_applied() {
    use werewolf_core::settle::{NightRules, SameGuardAndSave};

    fn killed_under(rules: NightRules) -> bool {
        let mut table = Table::new(
            by_id("twelve_guard").expect("twelve_guard"),
            99,
            CHAT,
            RecordingBot::default(),
        );
        table.set_night_rules(rules);
        for seat in 1..=12 {
            table.seat(seat, user_of(seat)).expect("入座");
        }
        table.start(7).expect("开局");
        let guard = alive_with_role(&table, Role::Guard)[0];
        let witch = alive_with_role(&table, Role::Witch)[0];
        let wolf = alive_with_role(&table, Role::Wolf)[0];
        let victim = table
            .state()
            .players()
            .iter()
            .find(|p| p.alive && p.role == Role::Villager)
            .expect("村民")
            .seat;
        // 夜内严格顺序：守卫 → 狼 → 女巫解药。
        table
            .act(
                None,
                Action::GuardProtect {
                    seat: guard,
                    target: victim,
                },
            )
            .expect("守");
        table
            .act(
                None,
                Action::WolfKill {
                    seat: wolf,
                    target: Some(victim),
                },
            )
            .expect("刀");
        let mut to_witch = 0;
        while table.state().night_stage() != werewolf_core::NightStage::WitchSave {
            table.act(None, Action::Advance).expect("夜段推进");
            to_witch += 1;
            assert!(to_witch < 10, "夜段推进卡住");
        }
        table
            .act(None, Action::WitchHeal { seat: witch })
            .expect("救");
        let mut guard_night = 0;
        while table.state().phase() == Phase::Night {
            table.act(None, Action::Advance).expect("夜段推进");
            guard_night += 1;
            assert!(guard_night < 10, "夜段推进卡住");
        }
        !table
            .state()
            .players()
            .iter()
            .find(|p| p.seat == victim)
            .expect("玩家存在")
            .alive
    }

    // 默认：同守同救 = 死（奶穿）。
    assert!(killed_under(NightRules::default()));
    // 配置同守同救 = 活：守卫+解药同时命中应当活下来。
    assert!(!killed_under(NightRules {
        same_guard_and_save: SameGuardAndSave::Alive,
        guard_no_repeat: true,
    }));
}

#[test]
fn vote_mode_buttons_forces_buttons_even_when_poll_fits() {
    use werewolf_tg::VoteMode;

    fn table_with_mode(mode: VoteMode) -> Table<RecordingBot> {
        let mut table = Table::new(
            by_id("six").expect("six"),
            99,
            CHAT,
            RecordingBot::default(),
        );
        for seat in 1..=6 {
            table.seat(seat, user_of(seat)).expect("入座");
        }
        table.start(11).expect("开局");
        table.set_vote_mode(mode);
        // 推进到投票：夜→天亮→发言×6。
        for _ in 0..20 {
            if table.state().phase() == Phase::Voting {
                break;
            }
            table.act(None, Action::Advance).expect("推进");
        }
        assert_eq!(table.state().phase(), Phase::Voting);
        table
    }

    let mut auto = table_with_mode(VoteMode::Auto);
    let (id, _) = auto.open_poll().expect("应发起投票");
    assert_ne!(id, 0, "Auto：6 人时应使用原生 Poll");

    let mut buttons = table_with_mode(VoteMode::Buttons);
    let (id, _) = buttons.open_poll().expect("应发起投票");
    assert_eq!(id, 0, "Buttons：强制按钮，不应创建 Poll");
    assert!(
        buttons.port().calls.iter().any(|c| matches!(
            c,
            Call::Text(_, t) if t.contains("vote.mode=buttons")
        )),
        "按钮消息应说明按配置强制按钮"
    );
}

#[test]
fn explode_command_is_wolf_only() {
    let mut table = Table::new(
        by_id("six").expect("six"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    for seat in 1..=6 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.start(3).expect("开局");
    for _ in 0..3 {
        if table.state().phase() == Phase::Speaking {
            break;
        }
        table.act(None, Action::Advance).expect("推进");
    }
    assert_eq!(table.state().phase(), Phase::Speaking);
    let wolf = table
        .state()
        .players()
        .iter()
        .find(|p| p.alive && p.role == Role::Wolf)
        .expect("狼")
        .seat;
    let villager = table
        .state()
        .players()
        .iter()
        .find(|p| p.alive && p.role == Role::Villager)
        .expect("村民")
        .seat;
    // 村民自爆被拒。
    assert!(matches!(
        table.run_command(user_of(villager), false, "/explode"),
        CommandOutcome::Refused(_)
    ));
    // 狼人自爆成功并直接入夜。
    assert!(matches!(
        table.run_command(user_of(wolf), false, "/explode"),
        CommandOutcome::Ok(_)
    ));
    assert_eq!(table.state().phase(), Phase::Night);
}

#[test]
fn vote_mode_poll_forces_native_poll() {
    let mut table = Table::new(
        by_id("six").expect("six"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    table.set_vote_mode(werewolf_tg::VoteMode::Poll);
    for seat in 1..=6 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.start(3).expect("开局");
    for _ in 0..3 {
        if table.state().phase() == Phase::Speaking {
            break;
        }
        table.act(None, Action::Advance).expect("推进");
    }
    assert_eq!(table.state().phase(), Phase::Speaking);
    while table.state().phase() != Phase::Voting {
        table.act(None, Action::Advance).expect("推进到投票");
    }
    let poll = table.open_poll().expect("投票阶段应能开投票");
    assert_eq!(poll.1.len(), 6);
    assert!(
        table
            .port()
            .calls
            .iter()
            .any(|c| matches!(c, Call::Poll(_))),
        "vote.mode=poll 时必须发起原生投票：{:?}",
        table.port().calls
    );
}

#[test]
fn explode_stops_open_poll() {
    let mut table = Table::new(
        by_id("six").expect("six"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    for seat in 1..=6 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.start(3).expect("开局");
    for _ in 0..3 {
        if table.state().phase() == Phase::Speaking {
            break;
        }
        table.act(None, Action::Advance).expect("推进");
    }
    while table.state().phase() != Phase::Voting {
        table.act(None, Action::Advance).expect("推进到投票");
    }
    let poll = table.open_poll().expect("开投票");
    assert_eq!(poll.0, 1, "RecordingBot 的 poll id");
    let wolf = table
        .state()
        .players()
        .iter()
        .find(|p| p.alive && p.role == Role::Wolf)
        .expect("狼")
        .seat;
    assert!(matches!(
        table.run_command(user_of(wolf), false, "/explode"),
        CommandOutcome::Ok(_)
    ));
    assert_eq!(table.state().phase(), Phase::Night);
    assert!(
        table
            .port()
            .calls
            .iter()
            .any(|c| matches!(c, Call::StopPoll(_))),
        "自爆离场必须关闭仍在进行的原生投票：{:?}",
        table.port().calls
    );
}

#[test]
fn join_warns_when_private_unreachable() {
    let bot = RecordingBot {
        fail_private: true,
        ..RecordingBot::default()
    };
    let mut table = Table::new(by_id("six").expect("six"), 99, CHAT, bot);
    let joined = table.run_command(user_of(1), false, "/join");
    assert!(matches!(joined, CommandOutcome::Ok(_)));
    assert!(
        table
            .port()
            .calls
            .iter()
            .any(|c| matches!(c, Call::Text(_, t) if t.contains("还没私聊机器人"))),
        "私聊不可达时必须在群里提示：{:?}",
        table.port().calls
    );
}

#[test]
fn start_warns_when_role_cards_undeliverable() {
    let mut table = Table::new(
        by_id("six").expect("six"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    for seat in 1..=6 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.port_mut().fail_private = true;
    table.start(3).expect("开局");
    assert!(
        table
            .port()
            .calls
            .iter()
            .any(|c| matches!(c, Call::Text(_, t) if t.contains("身份卡投递失败"))),
        "私聊不可达时开局必须提示哪些座位收不到身份卡：{:?}",
        table.port().calls
    );
}

#[test]
fn rules_command_lists_board_and_win_condition() {
    let mut table = Table::new(
        by_id("nine").expect("九人局"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    let out = table.run_command(user_of(1), true, "/rules");
    let text = match out {
        CommandOutcome::Ok(t) => t,
        other => panic!("{other:?}"),
    };
    assert!(text.contains("9 人经典局"), "{text}");
    assert!(text.contains("狼人 ×3"), "{text}");
    assert!(text.contains("屠边"), "{text}");
}

#[test]
fn rules_command_covers_twelve_guard_board() {
    let mut table = Table::new(
        by_id("twelve_guard").expect("十二人守卫局"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    let text = match table.run_command(user_of(1), true, "/rules") {
        CommandOutcome::Ok(t) => t,
        other => panic!("{other:?}"),
    };
    assert!(text.contains("12"), "{text}");
    assert!(text.contains("守卫 ×1"), "{text}");
    assert!(text.contains("屠边") || text.contains("屠城"), "{text}");
}

#[test]
fn twelve_guard_board_starts_and_progresses() {
    let mut table = Table::new(
        by_id("twelve_guard").expect("十二人守卫局"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    for seat in 1..=12 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.start(11).expect("12 人满员开局");
    assert_eq!(table.state().phase(), Phase::Night);
    assert_eq!(table.users().len(), 12);
    let mut guard = 0;
    let mut saw_voting = false;
    while guard < 400 {
        guard += 1;
        if table.state().phase() == Phase::Voting {
            saw_voting = true;
        }
        if table.state().result().is_some() {
            break;
        }
        if table.state().phase() == Phase::Night {
            if let (Some(&wolf), Some(&victim)) = (
                alive_with_role(&table, Role::Wolf).first(),
                alive_with_role(&table, Role::Villager).first(),
            ) {
                let _ = table.act(
                    None,
                    Action::WolfKill {
                        seat: wolf,
                        target: Some(victim),
                    },
                );
            }
        }
        if table.state().pending_hunter().is_some() {
            let hunter = table.state().pending_hunter().expect("hunter");
            let _ = table.act(
                None,
                Action::HunterShoot {
                    seat: hunter,
                    target: None,
                },
            );
        }
        let _ = table.act(None, Action::Advance);
    }
    assert!(
        saw_voting || table.state().result().is_some(),
        "12 人局应走到投票或结束，guard={guard} phase={:?}",
        table.state().phase()
    );
}

#[test]
fn lobby_add_and_kick_ai() {
    let mut table = Table::new(
        by_id("six").expect("six"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    // 非管理员不能加 AI。
    let refused = table.run_command(user_of(9), false, "/addai");
    assert!(matches!(refused, CommandOutcome::Refused(_)), "{refused:?}");

    // 管理员补一个 AI 到空位（1 号）。
    let ok = table.run_command(user_of(9), true, "/addai");
    assert!(matches!(ok, CommandOutcome::Ok(_)), "{ok:?}");
    assert!(table.is_ai(1), "1 号应是 AI");
    assert_eq!(table.state().phase(), Phase::Lobby);

    // 指定座位再加一个。
    let ok = table.run_command(user_of(9), true, "/addai 3");
    assert!(matches!(ok, CommandOutcome::Ok(_)), "{ok:?}");
    assert!(table.is_ai(3));

    // 已有人的座位不能加 AI。
    table.seat(2, user_of(2)).expect("入座");
    let refused = table.run_command(user_of(9), true, "/addai 2");
    assert!(matches!(refused, CommandOutcome::Refused(_)), "{refused:?}");

    // 移出 AI。
    let ok = table.run_command(user_of(9), true, "/kickai 1");
    assert!(matches!(ok, CommandOutcome::Ok(_)), "{ok:?}");
    assert!(!table.is_ai(1));
    assert_eq!(table.state().players().len(), 2, "1 号已离座");

    // 非 AI 座位不能 /kickai。
    let refused = table.run_command(user_of(9), true, "/kickai 2");
    assert!(matches!(refused, CommandOutcome::Refused(_)), "{refused:?}");
}

#[test]
fn board_shows_current_night_stage() {
    let nine = table(); // nine：入夜即狼人段
    let text = nine.render_board(Some(30));
    assert!(text.contains("黑夜 · 狼人行动"), "{text}");

    let mut twelve = Table::new(
        by_id("twelve_guard").expect("twelve_guard"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    for seat in 1..=12 {
        twelve.seat(seat, user_of(seat)).expect("入座");
    }
    twelve.start(3).expect("开局");
    let text = twelve.render_board(Some(30));
    assert!(text.contains("黑夜 · 守卫行动"), "{text}");
}

#[test]
fn reconcile_forces_real_state_for_every_seat() {
    let mut t = Table::new(
        werewolf_core::by_id("six").expect("six"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    for seat in 1..=6 {
        t.seat(seat, user_of(seat)).expect("入座");
    }
    t.start(3).expect("开局");
    // 模拟「进程重启后 VoiceEngine 记忆全丢」：恢复出来的 Table 会以为全员可发言。
    let (muted, freed) = t.reconcile_voice();
    assert_eq!(muted, 6, "夜里全员禁言");
    assert_eq!(freed, 0);
    // 六个座位都真发了一次禁言（不看记忆）。
    let bot = t.port();
    for seat in 1..=6 {
        assert!(
            restrict_of(bot, user_of(seat)).contains(&false),
            "{seat} 号应被下发禁言，实际 {:?}",
            restrict_of(bot, user_of(seat))
        );
    }
}

#[test]
fn reconcile_frees_only_current_speaker_when_speaking() {
    let mut t = table(); // nine：入夜
    // 推进到白天发言阶段
    while t.state().phase() == Phase::Night {
        let _ = t.advance();
    }
    while matches!(t.state().phase(), Phase::Dawn | Phase::LastWords) {
        let _ = t.advance();
    }
    assert_eq!(t.state().phase(), Phase::Speaking, "应进入发言人轮次");
    let (muted, freed) = t.reconcile_voice();
    assert_eq!(freed, 1, "只有当前发言人被解禁");
    assert_eq!(muted, 8, "其余 8 人禁言");
    let bot = t.port();
    let speaker = t.state().speaker().expect("有发言人");
    assert_eq!(restrict_of(bot, user_of(speaker)).last(), Some(&true));
    for seat in 1..=9 {
        if seat != speaker {
            assert_eq!(
                restrict_of(bot, user_of(seat)).last(),
                Some(&false),
                "{seat} 号应被禁言"
            );
        }
    }
}
