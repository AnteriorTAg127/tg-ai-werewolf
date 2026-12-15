//! 12 人局：警长 12 候选（>10 → 内联按钮）→ 加权计票 → 放逐警长移交徽章 →
//! 连续放逐直到一方获胜；全程断言禁言状态在终局全部解除。
//!
//! 这一局不依赖 Room 的计时器：所有推进都由 `advance()` / 命令模拟，等价于
//! 「所有阶段都超时」的极端场景，用来验证 12 人板在压力下的阶段机不会卡死。

use std::collections::HashMap;

use werewolf_core::{BadgeMode, Phase, Seat, board::by_id, vote::VOTE_UNIT};
use werewolf_tg::commands::CommandOutcome;
use werewolf_tg::{BotPort, ChatId, MessageId, PollId, Table, UserId};

const CHAT: ChatId = -100_777;

#[derive(Clone, Default)]
struct Bot {
    restricts: Vec<(UserId, bool)>,
}

impl BotPort for Bot {
    fn send_text(&mut self, _chat: ChatId, _text: &str) -> Option<MessageId> {
        Some(1)
    }
    fn send_private(&mut self, _user: UserId, _text: &str) -> bool {
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, user: UserId, can_speak: bool) -> bool {
        self.restricts.push((user, can_speak));
        true
    }
    fn delete_message(&mut self, _chat: ChatId, _message_id: MessageId) {}
    fn create_poll(&mut self, _chat: ChatId, _question: &str, _options: &[String]) -> PollId {
        42
    }
    fn stop_poll(&mut self, _chat: ChatId, poll_id: PollId) {
        assert!(poll_id == 0 || poll_id == 42, "{poll_id}");
    }
}

fn user_of(seat: Seat) -> UserId {
    5000 + UserId::from(seat)
}

fn boot() -> Table<Bot> {
    let mut table = Table::new(by_id("twelve").expect("twelve"), 99, CHAT, Bot::default());
    // 本测试全程用内联按钮计票；新规则下原生 Poll 可用时不再同时发按钮。
    table.set_vote_mode(werewolf_tg::VoteMode::Buttons);
    table.set_sheriff(true, BadgeMode::Transfer, VOTE_UNIT * 3 / 2);
    for seat in 1..=12 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.start(7).expect("开局");
    table
}

/// 推进到某个阶段；途经的发言阶段一律 `/end`。
fn advance_until(table: &mut Table<Bot>, target: Phase) -> bool {
    for _ in 0..400 {
        if table.state().phase() == target {
            return true;
        }
        if let Some(speaker) = table.speaker() {
            let user = user_of(speaker);
            let _ = table.run_command(user, false, "/end");
        } else if table.advance().is_err() {
            return false;
        }
        if table.state().phase() == Phase::Finished {
            return false;
        }
    }
    false
}

#[test]
fn twelve_player_sheriff_buttons_weight_and_badge() {
    let mut table = boot();
    assert!(advance_until(&mut table, Phase::SheriffRun));

    // 11 人上警（候选人不能投票）→ 候选超过 Poll 上限，按钮计票；12 号是唯一选民。
    for seat in 1..=11 {
        assert!(matches!(
            table.run_command(user_of(seat), false, "/sheriff"),
            CommandOutcome::Ok(_)
        ));
    }
    assert_eq!(table.state().sheriff_candidates().len(), 11);
    assert!(advance_until(&mut table, Phase::SheriffVoting));
    let (_, plan) = table.open_poll().expect("竞选投票");
    let session = table.state().vote_spec().expect("竞选规则").session;
    assert_eq!(plan.len(), 11);
    assert!(table.record_button_vote(user_of(12), 1, Some(session)));
    table.close_poll().expect("结算竞选");
    let sheriff = table.state().sheriff().expect("应选出警长");
    assert_eq!(sheriff, 1, "唯一选民投 1 号");
    assert!(table.render_board(None).contains("👑"));

    // 第一天：警长票 1.5，两票普票恰好压过（2.0 > 1.5）。
    assert!(advance_until(&mut table, Phase::Voting));
    assert!(table.open_poll().is_some());
    let session = table.state().vote_spec().expect("放逐规则").session;
    assert!(table.record_button_vote(user_of(sheriff), 11, Some(session)));
    assert!(table.record_button_vote(user_of(4), 10, Some(session)));
    assert!(table.record_button_vote(user_of(5), 10, Some(session)));
    table.close_poll().expect("第一轮放逐");
    assert!(
        !table.state().player(10).expect("10 号").alive,
        "10 号应被放逐"
    );
    assert!(table.state().player(11).expect("11 号").alive);

    // 第二天：放逐警长 → 徽章移交。
    if table.state().phase() == Phase::PkSpeaking {
        let _ = advance_until(&mut table, Phase::Voting);
    }
    assert!(advance_until(&mut table, Phase::Voting));
    assert!(table.open_poll().is_some());
    let session = table.state().vote_spec().expect("放逐规则").session;
    for seat in 1..=12 {
        if seat != 10 && table.state().player(seat).expect("seat").alive && seat != sheriff {
            let _ = table.record_button_vote(user_of(seat), sheriff, Some(session));
        }
    }
    table.close_poll().expect("放逐警长");
    assert!(!table.state().player(sheriff).expect("sheriff").alive);
    let target = 5;
    if table.state().phase() == Phase::Badge {
        assert!(matches!(
            table.run_command(user_of(sheriff), false, &format!("/badge {target}")),
            CommandOutcome::Ok(_)
        ));
        assert_eq!(table.state().sheriff(), Some(target));
    } else {
        // 警长可能死在猎人枪下等异常路径：至少徽章不应留在死人身上。
        assert_ne!(table.state().sheriff(), Some(sheriff));
    }

    // 剩下的日子全部「放逐最低号存活者」，直到分出胜负。
    let mut guard = 0;
    while table.state().phase() != Phase::Finished && guard < 400 {
        guard += 1;
        match table.state().phase() {
            Phase::Voting | Phase::PkVoting => {
                if !table.poll_open() {
                    table.open_poll();
                }
                let Some(session) = table.state().vote_spec().map(|spec| spec.session) else {
                    continue;
                };
                let alive: Vec<Seat> = table.state().alive_seats();
                if let Some(&victim) = alive.first() {
                    for &seat in &alive {
                        if seat != victim {
                            // 不能投自己：被投者本人过票。
                            let _ = table.record_button_vote(user_of(seat), victim, Some(session));
                        }
                    }
                }
                table.close_poll().expect("结算放逐");
            }
            Phase::Badge => {
                let _ = table.advance();
            }
            _ => {
                if let Some(speaker) = table.speaker() {
                    if matches!(
                        table.run_command(user_of(speaker), false, "/end"),
                        CommandOutcome::Refused(_)
                    ) {
                        // 猎人遗言窗口被开枪挂起：`/shoot`（无参数）放弃开枪。
                        if let Some(hunter) = table.state().pending_hunter() {
                            let _ = table.run_command(user_of(hunter), false, "/shoot");
                        } else {
                            let _ = table.run_command(user_of(speaker), false, "/pass");
                        }
                    }
                } else if table.advance().is_err() {
                    if let Some(hunter) = table.state().pending_hunter() {
                        let _ = table.run_command(user_of(hunter), false, "/shoot");
                    }
                }
            }
        }
    }
    assert_eq!(
        table.state().phase(),
        Phase::Finished,
        "12 人局应在 400 步内结束"
    );
    assert!(table.state().result().is_some());

    // 终局：所有真人恢复群默认权限（P8）。
    let bot = table.port();
    let mut last: HashMap<UserId, bool> = HashMap::new();
    for (user, can) in bot.restricts.iter().copied() {
        last.insert(user, can);
    }
    for seat in 1..=12 {
        assert_eq!(
            last.get(&user_of(seat)),
            Some(&true),
            "{} 号赛末应被放开",
            seat
        );
    }
}

#[test]
fn twelve_board_capacity() {
    let mut table = Table::new(by_id("twelve").expect("twelve"), 99, CHAT, Bot::default());
    for seat in 1..=12 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    assert!(table.seat(0, user_of(1)).is_err(), "第 13 人应被拒绝");
}

#[test]
fn hunter_pass_skips_shot_at_dawn() {
    let mut table = boot();
    let (wolf, hunter) = {
        let players = table.state().players();
        (
            players
                .iter()
                .find(|p| p.role == werewolf_core::Role::Wolf)
                .expect("有狼")
                .seat,
            players
                .iter()
                .find(|p| p.role == werewolf_core::Role::Hunter)
                .expect("有猎人")
                .seat,
        )
    };
    assert!(matches!(
        table.run_command(user_of(wolf), false, &format!("/kill {hunter}")),
        CommandOutcome::Ok(_)
    ));
    let mut guard = 0;
    while table.state().phase() == Phase::Night {
        table.advance().expect("夜段推进");
        guard += 1;
        assert!(guard < 10, "夜段推进卡住");
    }
    assert_eq!(table.state().pending_hunter(), Some(hunter), "猎人应待开枪");
    // `/pass`（不区分发言/开枪）＝放弃开枪，随后 `/end` 完成遗言。
    assert!(matches!(
        table.run_command(user_of(hunter), false, "/pass"),
        CommandOutcome::Ok(_)
    ));
    assert_eq!(table.state().pending_hunter(), None);
}
