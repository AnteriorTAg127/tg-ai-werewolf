//! M2 验收：mock Bot API 端到端跑完 9 人局，断言禁言调用序列与次数、消息路由、
//! 未入座群友零打扰（`docs/PLAN.md` M2 / `docs/TESTVECTORS.md` §6）。

use std::collections::{BTreeMap, BTreeSet};
use werewolf_core::{Action, NightStage, Phase, Role, Seat, board::by_id};
use werewolf_tg::commands::CommandOutcome;
use werewolf_tg::{
    AdminPlayerPolicy, BotPort, ChatId, GroupMessageKind, HandleMessage, MessageId, PollId,
    RestoreMode, Table, UnmuteScope, UserId, VoicePermissions, VoiceSnapshot, parse_vote_callback,
};

const CHAT: ChatId = -100_777;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Text(ChatId, String),
    Private(UserId, String),
    Restrict(UserId, bool),
    Capture(UserId),
    RestoreSnapshot(UserId, VoiceSnapshot),
    Delete(ChatId, MessageId),
    Poll(String),
    StopPoll(PollId),
}

#[derive(Default)]
struct RecordingBot {
    calls: Vec<Call>,
    fail_private: bool,
    snapshot_for: BTreeMap<UserId, VoiceSnapshot>,
    capture_fail: BTreeSet<UserId>,
    poll_id: Option<PollId>,
    poll_message_id: Option<MessageId>,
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
    fn capture_voice(&mut self, _chat: ChatId, user: UserId) -> Option<VoiceSnapshot> {
        self.calls.push(Call::Capture(user));
        if self.capture_fail.contains(&user) {
            return None;
        }
        Some(
            self.snapshot_for
                .get(&user)
                .cloned()
                .unwrap_or(VoiceSnapshot::GroupDefault),
        )
    }
    fn restore_voice_snapshot(
        &mut self,
        _chat: ChatId,
        user: UserId,
        snapshot: &VoiceSnapshot,
    ) -> bool {
        self.calls
            .push(Call::RestoreSnapshot(user, snapshot.clone()));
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
    fn create_poll_message(
        &mut self,
        _chat: ChatId,
        question: &str,
        _options: &[String],
    ) -> (PollId, MessageId) {
        self.calls.push(Call::Poll(question.to_string()));
        let id = self.poll_id.unwrap_or(1);
        let message = self.poll_message_id.unwrap_or(id);
        (id, message)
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

fn finish_game(table: &mut Table<RecordingBot>) {
    let mut guard = 0;
    while table.state().result().is_none() && guard < 100 {
        guard += 1;
        if table.state().phase() == Phase::Night {
            if let (Some(&wolf), Some(victim)) = (
                alive_with_role(table, Role::Wolf).first(),
                alive_with_role(table, Role::Villager).first(),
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
        if let Some(hunter) = table.state().pending_hunter() {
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
        let calls = restrict_of(bot, user_of(seat));
        assert_eq!(calls.last(), Some(&false), "入围后最后一次权限必须是被禁言");
        assert_eq!(
            calls.iter().filter(|allowed| !**allowed).count(),
            1,
            "每位玩家只应被真正禁言一次（前序解禁不算）"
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
    assert!(
        restrict_of(table.port(), user_of(first)).ends_with(&[false, true]),
        "发言者最后一组权限应是禁言→放开"
    );

    // 非发言者发言：删除 + 私聊提醒。
    let other = (1..=9).find(|s| *s != first).expect("其他人");
    let verdict = table.on_group_message(user_of(other), 4242, GroupMessageKind::Text);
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
            table.on_group_message(user_of(first), 1, GroupMessageKind::Text),
            HandleMessage::Allowed {
                remaining: Some(expected)
            }
        );
    }
    assert_eq!(
        table.on_group_message(user_of(first), 9, GroupMessageKind::Text),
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
        table.on_group_message(user_of(other), 4242, GroupMessageKind::Text),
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
        let _ = table.on_group_message(user_of(first), 1, GroupMessageKind::Text);
    }
    let calls_before = table.port().calls.len();
    assert_eq!(
        table.on_group_message(user_of(first), 9, GroupMessageKind::Text),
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
        table.on_group_message(stranger, 1, GroupMessageKind::Text),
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
    let mut rules = table.rules().clone();
    rules.last_words_enabled = false;
    rules.first_night_words = false;
    rules.idiot_reveal_enabled = false;
    rules.pk_enabled = false;
    table.set_game_rules(rules);
    assert!(
        table.join_as_player(998, None).is_err(),
        "Finished 必须先 reset 回大厅，不能往上一局补座"
    );
    table.start(11).expect("终局后应能再开一局");
    assert_ne!(table.state().phase(), Phase::Finished);
    assert!(table.state().result().is_none());
    assert_eq!(table.state().phase(), Phase::Night);
    assert_eq!(table.users().len(), 9, "座位应保留");
    assert!(!table.rules().last_words_enabled, "换局必须保留规则快照");
    assert!(!table.rules().first_night_words);
    assert!(!table.rules().idiot_reveal_enabled);
    assert!(!table.rules().pk_enabled);
}

#[test]
fn finished_rejects_join_before_reset_even_with_a_free_seat() {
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
        if let Some(hunter) = table.state().pending_hunter() {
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
    assert!(matches!(
        table.run_command(user_of(9), false, "/leave"),
        CommandOutcome::Ok(_)
    ));
    assert_eq!(table.users().len(), 8);
    let err = table
        .join_as_player(998, Some(9))
        .expect_err("终局后不能直接补座");
    assert!(err.contains("先开下一局"), "应提示先 reset：{err}");
    assert!(table.seat_of(998).is_none());
}

#[test]
fn finished_fill_with_ai_prepares_next_lobby() {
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
        if let Some(hunter) = table.state().pending_hunter() {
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
    assert!(matches!(
        table.run_command(user_of(9), false, "/leave"),
        CommandOutcome::Ok(_)
    ));
    assert_eq!(table.users().len(), 8);
    assert_eq!(table.fill_with_ai(1).expect("终局后补 AI"), 1);
    assert_eq!(
        table.state().phase(),
        Phase::Lobby,
        "补位前必须先 reset 回大厅"
    );
    assert!(table.ai_seats().contains(&9), "AI 应补进空出的 9 号");
    assert_eq!(table.users().len(), 8);
    table.start(12).expect("8 真人 + 1 AI 应能开下一局");
    assert_eq!(table.state().phase(), Phase::Night);
    assert_eq!(table.ai_seats().len(), 1, "AI 座位跨局保留");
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
fn finished_restores_everyone() {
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
    // 终局必须恢复群默认权限（P8）：不能把全员永久留在禁言。
    for seat in 1..=9 {
        let calls = restrict_of(table.port(), user_of(seat));
        assert_eq!(calls.last(), Some(&true), "{seat} 号局终必须被放开");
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
        assert!(table.record_poll_answer(poll_id, user_of(seat), &[target_index]));
    }
    assert!(table.record_poll_answer(poll_id, user_of(5), &[]));
    assert!(
        !table.record_poll_answer(poll_id, user_of(5), &[99]),
        "越界选项被拒"
    );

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
    assert!(!table.record_poll_answer(1001, 1001, &[0]));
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
    // /unlock-all 是强制兜底：即使记忆已放开也重新下发群默认权限（P9 修复）。
    let before = table.port().calls.len();
    let _ = table.run_command(1, true, "/unlock-all");
    let extra_restrict = table.port().calls[before..]
        .iter()
        .filter(|c| matches!(c, Call::Restrict(_, true)))
        .count();
    assert_eq!(extra_restrict, 6, "强制解禁仍应覆盖所有已知座位");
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

    // 预言家 /check 狼 → 记录（先推进到预言家夜段）
    let seer = alive_with_role(&table, Role::Seer)[0];
    let mut check = table.run_command(user_of(seer), false, &format!("/check {wolf}"));
    for _ in 0..8 {
        if matches!(check, CommandOutcome::Ok(_)) {
            break;
        }
        table.act(None, Action::Advance).expect("推进夜段");
        check = table.run_command(user_of(seer), false, &format!("/check {wolf}"));
    }
    assert!(matches!(check, CommandOutcome::Ok(_)), "{check:?}");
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
fn dead_witch_my_hides_current_night_knife() {
    let mut table = table();
    let witch = alive_with_role(&table, Role::Witch)[0];
    for wolf in alive_with_role(&table, Role::Wolf) {
        assert!(matches!(
            table.run_command(user_of(wolf), false, &format!("/kill {witch}")),
            CommandOutcome::Ok(_)
        ));
    }
    let alive_text = match table.run_command(user_of(witch), false, "/my") {
        CommandOutcome::Ok(text) => text,
        other => panic!("活女巫 /my 应回复：{other:?}"),
    };
    assert!(
        alive_text.contains("刀口"),
        "活女巫应看到刀口：{alive_text}"
    );

    table
        .act(None, Action::Leave { seat: witch })
        .expect("女巫退群");
    let dead_text = match table.run_command(user_of(witch), false, "/my") {
        CommandOutcome::Ok(text) => text,
        other => panic!("已出局女巫 /my 应回复身份：{other:?}"),
    };
    assert!(dead_text.contains("已出局"), "{dead_text}");
    assert!(
        !dead_text.contains("刀口"),
        "已出局女巫 /my 不得显示当前夜刀口：{dead_text}"
    );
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
fn native_poll_stops_by_message_id_and_has_no_buttons() {
    let mut table = table();
    table.port_mut().poll_id = Some(77);
    table.port_mut().poll_message_id = Some(88);
    while table.state().phase() != Phase::Voting {
        table.act(None, Action::Advance).expect("推进到投票");
    }
    let before = table.port().calls.len();
    let (poll_id, _) = table.open_poll().expect("应发起原生投票");
    assert_eq!(poll_id, 77);
    let sent = &table.port().calls[before..];
    assert!(
        sent.iter().any(|c| matches!(c, Call::Poll(_))),
        "应创建原生投票：{sent:?}"
    );
    assert!(
        !sent.iter().any(|c| matches!(
            c,
            Call::Text(_, text) if text.contains("投票按钮")
        )),
        "原生投票成功时不能同时发内联按钮：{sent:?}"
    );
    table.abort_poll();
    assert!(
        table
            .port()
            .calls
            .iter()
            .any(|c| matches!(c, Call::StopPoll(88))),
        "stop_poll 必须使用承载投票消息的 message id：{:?}",
        table.port().calls
    );
    assert!(
        !table
            .port()
            .calls
            .iter()
            .any(|c| matches!(c, Call::StopPoll(77))),
        "stop_poll 不能误用 poll id：{:?}",
        table.port().calls
    );
}

#[test]
fn native_poll_answer_gives_receipt_and_rejects_bad_choice() {
    let mut table = table();
    while table.state().phase() != Phase::Voting {
        table.act(None, Action::Advance).expect("推进到投票");
    }
    let (poll_id, plan) = table.open_poll().expect("应发起原生投票");
    let voter = plan.seats()[0];
    let option_of_target = 1;
    let before = table.port().calls.len();
    assert!(table.record_poll_answer(poll_id, user_of(voter), &[option_of_target]));
    assert!(
        table.port().calls[before..].iter().any(|c| matches!(
            c,
            Call::Private(user, text)
                if *user == user_of(voter) && text.contains("已记录你的票")
        )),
        "原生投票成功应私聊回执：{:?}",
        &table.port().calls[before..]
    );
    let before = table.port().calls.len();
    assert!(!table.record_poll_answer(poll_id, user_of(voter), &[99]));
    assert!(
        table.port().calls[before..].iter().any(|c| matches!(
            c,
            Call::Private(user, text)
                if *user == user_of(voter) && text.contains("投票未记录")
        )),
        "无效选项应私聊失败原因：{:?}",
        &table.port().calls[before..]
    );
}

#[test]
fn native_poll_hint_does_not_mention_buttons() {
    let mut table = table();
    while table.state().phase() != Phase::Voting {
        table.act(None, Action::Advance).expect("推进到投票");
    }
    table.open_poll().expect("应发起原生投票");
    let voter = table
        .state()
        .players()
        .iter()
        .find(|p| p.alive)
        .expect("活人")
        .seat;
    let out = table.run_command(user_of(voter), false, "/my");
    let CommandOutcome::Ok(text) = out else {
        panic!("应返回提示，实际 {out:?}");
    };
    assert!(
        text.contains("投票消息") && !text.contains("投票按钮"),
        "原生投票时提示不应再引导按钮：{text}"
    );
}

#[test]
fn command_vote_shares_native_poll_ballot() {
    let mut table = table();
    while table.state().phase() != Phase::Voting {
        table.act(None, Action::Advance).expect("推进到投票");
    }
    let (poll_id, plan) = table.open_poll().expect("应发起原生投票");
    assert_ne!(poll_id, 0);
    let voter = plan.seats()[0];
    let target = plan.seats()[1];
    let out = table.run_command(user_of(voter), false, &format!("/vote {target}"));
    assert!(
        matches!(out, CommandOutcome::Ok(_)),
        "/vote 应成功：{out:?}"
    );
    assert_eq!(
        table.current_votes(),
        vec![(voter, target)],
        "/vote 与原生 Poll 必须写同一个票箱"
    );
    assert!(table.poll_open(), "/vote 不能清掉已开的 Poll");
}

#[test]
fn button_vote_without_open_poll_is_rejected_with_reason() {
    let mut table = table();
    table.set_vote_mode(werewolf_tg::VoteMode::Buttons);
    while table.state().phase() != Phase::Voting {
        table.act(None, Action::Advance).expect("推进到投票");
    }
    let session = table.state().vote_spec().expect("投票规则").session;
    let voter = table
        .state()
        .players()
        .iter()
        .find(|p| p.alive)
        .expect("活人")
        .seat;
    let before = table.port().calls.len();
    assert!(!table.record_button_vote_round(user_of(voter), 2, Some(session), table.round_no()));
    assert!(
        table.port().calls[before..].iter().any(|c| matches!(
            c,
            Call::Private(user, text)
                if *user == user_of(voter) && text.contains("没有进行中的投票")
        )),
        "未开 Poll 时按钮票应明确拒绝：{:?}",
        &table.port().calls[before..]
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

#[test]
fn vote_hint_tells_players_group_is_muted_and_buttons_work() {
    let mut t = table();
    t.set_vote_mode(werewolf_tg::VoteMode::Buttons);
    let mut guard = 0;
    while t.state().phase() != Phase::Voting {
        t.act(None, Action::Advance).expect("推进到投票");
        guard += 1;
        assert!(guard < 40, "投票阶段未到");
    }
    t.open_poll().expect("应开按钮投票");
    let seat = alive_with_role(&t, Role::Villager)[0];
    let text = match t.run_command(user_of(seat), false, "/my") {
        CommandOutcome::Ok(text) => text,
        other => panic!("/my 应返回提示：{other:?}"),
    };
    assert!(text.contains("投票按钮"), "应提示按钮入口：{text}");
    assert!(text.contains("禁言"), "应说明群内已禁言：{text}");
    assert!(!text.contains("群里点选项"), "不应再提示群里选项：{text}");
}

#[test]
fn stale_vote_session_is_rejected_and_old_callback_has_no_session() {
    let mut t = table();
    let mut guard = 0;
    while t.state().phase() != Phase::Voting {
        t.act(None, Action::Advance).expect("推进到投票");
        guard += 1;
        assert!(guard < 40);
    }
    t.open_poll().expect("开票");
    let session = t.state().vote_spec().expect("投票规则").session;
    assert_eq!(
        parse_vote_callback(&format!("wv:{CHAT}:2")),
        None,
        "旧式两段 callback 不应解析"
    );
    assert_eq!(
        parse_vote_callback(&format!("wv:{CHAT}:2:{session}")),
        None,
        "缺少局次的旧三段 callback 不应解析"
    );
    let round = t.round_no();
    assert_eq!(
        parse_vote_callback(&format!("wv:{CHAT}:2:{session}:{round}")),
        Some((CHAT, 2, session, round))
    );
    assert!(
        !t.record_button_vote(user_of(1), 2, Some(session + 1)),
        "上一轮按钮不能投进当前票箱"
    );
    assert!(t.poll_open(), "被拒绝的旧按钮不能清空当前票箱");
}

#[test]
fn callback_from_previous_round_is_rejected_even_when_session_restarts() {
    let mut t = table();
    t.set_vote_mode(werewolf_tg::VoteMode::Buttons);
    let mut guard = 0;
    while t.state().phase() != Phase::Voting {
        t.act(None, Action::Advance).expect("推进到投票");
        guard += 1;
        assert!(guard < 40);
    }
    t.open_poll().expect("第一局开票");
    let old_session = t.state().vote_spec().expect("投票规则").session;
    let old_round = t.round_no();
    finish_game(&mut t);
    t.start(11).expect("第二局");
    let mut guard = 0;
    while t.state().phase() != Phase::Voting {
        t.act(None, Action::Advance).expect("推进到第二局投票");
        guard += 1;
        assert!(guard < 40);
    }
    t.open_poll().expect("第二局开票");
    let new_session = t.state().vote_spec().expect("第二局投票规则").session;
    assert_eq!(
        old_session, new_session,
        "核心 vote_session 换局后从 1 重计，单靠 session 无法区分"
    );
    assert!(t.round_no() > old_round);
    assert!(
        !t.record_button_vote_round(user_of(1), 2, Some(old_session), old_round),
        "上一局按钮必须拒绝，即使 session 数字相同"
    );
    assert!(t.poll_open(), "旧按钮不得清空新票箱");
    assert!(
        t.record_button_vote_round(user_of(1), 2, Some(new_session), t.round_no()),
        "当前局按钮应被接受"
    );
}

#[test]
fn pass_at_night_never_fakes_success_for_players_with_no_action() {
    let mut t = table();
    assert_eq!(t.state().night_stage(), NightStage::Wolf);
    let villager = alive_with_role(&t, Role::Villager)
        .into_iter()
        .next()
        .expect("villager");
    let before = t.state().night_stage();
    match t.run_command(user_of(villager), false, "/pass") {
        CommandOutcome::Refused(reason) => {
            assert!(reason.contains("没有需要你放弃的行动"), "{reason}");
        }
        other => panic!("无夜间行动的村民必须被拒绝，不能伪造成功：{other:?}"),
    }
    assert_eq!(
        t.state().night_stage(),
        before,
        "被拒绝的 /pass 不能推进阶段"
    );
    // 狼人空刀仍是合法的夜间动作；三只狼都放弃后才结算，并进入女巫解药段。
    let wolves = alive_with_role(&t, Role::Wolf);
    assert_eq!(wolves.len(), 3);
    for wolf in wolves {
        match t.run_command(user_of(wolf), false, "/pass") {
            CommandOutcome::Ok(reason) => assert!(reason.contains("空刀"), "{reason}"),
            other => panic!("狼人空刀应成功：{other:?}"),
        }
    }
    // 空刀后核心先进入预言家段；预言家也放弃后必须进入女巫解药段（不能被空刀跳过）。
    let seer = alive_with_role(&t, Role::Seer)
        .into_iter()
        .next()
        .expect("seer");
    assert_eq!(t.state().night_stage(), NightStage::Seer);
    assert!(matches!(
        t.run_command(user_of(seer), false, "/pass"),
        CommandOutcome::Ok(_)
    ));
    assert_eq!(t.state().phase(), Phase::Night);
    assert_eq!(
        t.state().night_stage(),
        NightStage::WitchPoison,
        "无刀口时核心正确跳过解药段（没有可救目标），但必须继续到女巫毒药段，不能卡在狼人段"
    );
}

#[test]
fn default_text_only_treats_caption_as_non_text_but_text_media_counts() {
    let mut t = table();
    let mut guard = 0;
    while t.state().phase() != Phase::Speaking {
        t.act(None, Action::Advance).expect("推进到发言");
        guard += 1;
        assert!(guard < 40, "发言阶段未到");
    }
    let speaker = t.speaker().expect("有发言人");
    assert_eq!(
        t.on_group_message(user_of(speaker), 500, GroupMessageKind::Caption),
        HandleMessage::NonText { warnings: 1 },
        "默认 TextOnly 下，带说明的媒体不算文字发言"
    );
    assert!(
        t.port()
            .calls
            .iter()
            .any(|c| matches!(c, Call::Delete(CHAT, 500))),
        "Caption 应被撤回"
    );
    // TextMedia 模式下 Caption 才计入文字配额。
    t.set_unmute_scope(UnmuteScope::TextMedia);
    assert_eq!(
        t.on_group_message(user_of(speaker), 501, GroupMessageKind::Caption),
        HandleMessage::Allowed { remaining: Some(2) },
        "TextMedia 下 Caption 算一条文字"
    );
    assert_eq!(
        t.on_group_message(user_of(speaker), 502, GroupMessageKind::Text),
        HandleMessage::Allowed { remaining: Some(1) }
    );
}

#[test]
fn close_poll_is_atomic_when_a_boxed_vote_becomes_invalid() {
    let mut t = table();
    t.set_vote_mode(werewolf_tg::VoteMode::Buttons);
    let mut guard = 0;
    while t.state().phase() != Phase::Voting {
        t.act(None, Action::Advance).expect("推进到投票");
        guard += 1;
        assert!(guard < 40);
    }
    t.open_poll().expect("开票");
    let session = t.state().vote_spec().expect("投票规则").session;
    assert!(t.record_button_vote(user_of(1), 2, Some(session)));
    // 投票后 1 号退群：票箱里的这张票已变成非法票。
    t.member_left(user_of(1));
    let before = t.port().calls.len();
    let err = t.close_poll().expect_err("非法票必须拒绝结算");
    let _ = err;
    assert!(
        !t.port().calls[before..]
            .iter()
            .any(|c| matches!(c, Call::Text(_, text) if text.contains("投票结果"))),
        "校验失败前绝不能先公示票型"
    );
    assert!(t.poll_open(), "结算失败必须保留票箱，不能半结算");
}

#[test]
fn failed_start_after_finished_releases_stale_mutes() {
    let mut t = table();
    let mut guard = 0;
    while t.state().result().is_none() && guard < 120 {
        guard += 1;
        if t.state().phase() == Phase::Night {
            if let (Some(&wolf), Some(victim)) = (
                alive_with_role(&t, Role::Wolf).first(),
                alive_with_role(&t, Role::Villager).first(),
            ) {
                let _ = t.act(
                    None,
                    Action::WolfKill {
                        seat: wolf,
                        target: Some(*victim),
                    },
                );
            }
        }
        if let Some(hunter) = t.state().pending_hunter() {
            let _ = t.act(
                None,
                Action::HunterShoot {
                    seat: hunter,
                    target: None,
                },
            );
        } else {
            let _ = t.act(None, Action::Advance);
        }
    }
    assert_eq!(t.state().phase(), Phase::Finished);
    t.set_dm_preflight(true);
    let before = t.port().calls.len();
    let err = t.start(5).expect_err("未私聊预检失败");
    assert!(err.zh().contains("还没私聊过"), "{}", err.zh());
    let released = t.port().calls[before..]
        .iter()
        .filter(|c| matches!(c, Call::Restrict(_, true)))
        .count();
    assert_eq!(
        released,
        9,
        "失败重开也必须先恢复群默认权限：{:?}",
        &t.port().calls[before..]
    );
    assert_eq!(t.state().phase(), Phase::Lobby);
    // 之后管理员 /unlock-all 仍应再次强制下发（记忆新引擎全是 true）。
    let before = t.port().calls.len();
    assert!(matches!(
        t.run_command(1, true, "/unlock-all"),
        CommandOutcome::Ok(_)
    ));
    let released = t.port().calls[before..]
        .iter()
        .filter(|c| matches!(c, Call::Restrict(_, true)))
        .count();
    assert_eq!(released, 9, "/unlock-all 必须真实释放所有座位");
}

#[test]
fn admin_join_rejects_before_seating_and_allow_under_reject_policy_is_refused() {
    let mut t = Table::new(
        by_id("nine").expect("nine"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    t.set_admin_policy(AdminPlayerPolicy::Reject);
    assert!(t.join_as_player_with_admin(777, Some(3), true).is_err());
    assert_eq!(t.seat_of(777), None, "被拒绝的管理员不能留下座位");
    assert!(t.join_as_player_with_admin(778, Some(3), false).is_ok());
    t.set_admin_policy(AdminPlayerPolicy::Allow);
    assert!(t.join_as_player_with_admin(777, Some(4), true).is_ok());
}

#[test]
fn chat_default_mode_does_not_capture_individual_permissions() {
    let table = table();
    assert!(table.voice_snapshots().is_empty(), "默认群默认模式不抓快照");
    assert!(
        !table
            .port()
            .calls
            .iter()
            .any(|c| matches!(c, Call::Capture(_))),
        "ChatDefault 不应读取成员权限"
    );
}

#[test]
fn snapshot_mode_captures_at_start_and_restores_individual_permissions() {
    let restricted = VoiceSnapshot::Restricted(VoicePermissions {
        can_send_messages: true,
        can_send_photos: false,
        ..VoicePermissions::default()
    });
    let mut bot = RecordingBot::default();
    bot.snapshot_for.insert(user_of(1), restricted.clone());
    bot.capture_fail.insert(user_of(2));
    let mut table = Table::new(by_id("nine").expect("nine"), 99, CHAT, bot);
    for seat in 1..=9 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.set_restore_mode(RestoreMode::Snapshot);
    table.start(7).expect("开局");
    assert_eq!(
        table.voice_snapshots().get(&user_of(1)),
        Some(&restricted),
        "开局前必须捕获个体权限"
    );
    assert!(
        table.snapshot_missing_users().contains(&user_of(2)),
        "读取失败必须登记，不能当成无限制"
    );
    let before = table.port().calls.len();
    let _ = table.unlock_all();
    let calls = &table.port().calls[before..];
    assert!(
        calls.contains(&Call::RestoreSnapshot(user_of(1), restricted.clone())),
        "Snapshot 必须回填个体权限: {calls:?}"
    );
    assert!(
        calls.contains(&Call::RestoreSnapshot(
            user_of(3),
            VoiceSnapshot::GroupDefault
        )),
        "无个体限制者按群默认恢复: {calls:?}"
    );
    assert!(
        calls.contains(&Call::Restrict(user_of(2), true)),
        "读取失败者降级群默认，而非永久失联: {calls:?}"
    );
}

#[test]
fn snapshot_mode_recaptures_on_second_round() {
    let mut bot = RecordingBot::default();
    bot.capture_fail.insert(user_of(1));
    let mut table = Table::new(by_id("nine").expect("nine"), 99, CHAT, bot);
    for seat in 1..=9 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.set_restore_mode(RestoreMode::Snapshot);
    table.start(7).expect("第一局");
    assert!(table.snapshot_missing_users().contains(&user_of(1)));
    finish_game(&mut table);
    // 第二局前权限已修好：必须重新捕获，而不是沿用第一局失败记录。
    let restricted = VoiceSnapshot::Restricted(VoicePermissions {
        can_send_messages: true,
        ..VoicePermissions::default()
    });
    table
        .port_mut()
        .snapshot_for
        .insert(user_of(1), restricted.clone());
    table.port_mut().capture_fail.remove(&user_of(1));
    let before = table.port().calls.len();
    table.start(11).expect("第二局");
    let captures_after = table.port().calls[before..]
        .iter()
        .filter(|c| matches!(c, Call::Capture(_)))
        .count();
    assert_eq!(captures_after, 9, "换局必须按当轮状态重新抓快照");
    assert_eq!(table.voice_snapshots().get(&user_of(1)), Some(&restricted));
    assert!(table.snapshot_missing_users().is_empty());
}
