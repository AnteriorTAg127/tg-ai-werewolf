//! 警长在 Telegram 层的交互：`/sheriff` 报名 → `/end`/超时进投票 → Poll 选举 →
//! 状态板显示 👑 → `/badge` 移交。

use werewolf_core::{BadgeMode, Phase, Seat, board::by_id, vote::VOTE_UNIT};
use werewolf_tg::commands::CommandOutcome;
use werewolf_tg::{BotPort, ChatId, PollId, Table, UserId};

const CHAT: ChatId = -100_999;

#[derive(Clone, Default)]
struct Bot;

impl BotPort for Bot {
    fn send_text(&mut self, _chat: ChatId, _text: &str) -> Option<i64> {
        Some(1)
    }
    fn send_private(&mut self, _user: UserId, _text: &str) -> bool {
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, _user: UserId, _can_speak: bool) -> bool {
        true
    }
    fn delete_message(&mut self, _chat: ChatId, _message_id: i64) {}
    fn create_poll(&mut self, _chat: ChatId, _question: &str, _options: &[String]) -> PollId {
        7
    }
    fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
}

fn user_of(seat: Seat) -> UserId {
    2000 + UserId::from(seat)
}

fn table() -> Table<Bot> {
    let mut table = Table::new(by_id("nine").expect("nine"), 99, CHAT, Bot);
    table.set_sheriff(true, BadgeMode::Transfer, VOTE_UNIT * 3 / 2);
    for seat in 1..=9 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.start(7).expect("开局");
    table
}

#[test]
fn sheriff_command_poll_and_board() {
    let mut table = table();
    // 首夜直接推进到竞选报名（空过夜内各段 → 天亮 → 竞选）
    let mut guard = 0;
    while table.state().phase() != Phase::SheriffRun {
        table.advance().expect("推进到竞选");
        guard += 1;
        assert!(guard < 20, "phase={:?}", table.state().phase());
    }
    let hint = match table.run_command(user_of(1), false, "/my") {
        CommandOutcome::Ok(text) => text,
        other => panic!("/my 应返回上警提示：{other:?}"),
    };
    assert!(hint.contains("/sheriff"), "上警提示应指向真实命令：{hint}");
    assert!(
        !hint.contains("withdraw"),
        "不能宣传不存在的 /withdraw：{hint}"
    );

    assert!(matches!(
        table.run_command(user_of(2), false, "/sheriff"),
        CommandOutcome::Ok(_)
    ));
    assert!(matches!(
        table.run_command(user_of(3), false, "/sheriff"),
        CommandOutcome::Ok(_)
    ));
    assert_eq!(table.state().sheriff_candidates(), [2, 3]);

    table.advance().expect("进入竞选发言");
    assert_eq!(table.state().phase(), Phase::SheriffSpeech);
    assert_eq!(table.state().speaker(), Some(2));
    // `/end` 直接把发言权交给下一位候选人
    assert!(matches!(
        table.run_command(user_of(2), false, "/end"),
        CommandOutcome::Ok(_)
    ));
    assert_eq!(table.state().speaker(), Some(3));
    assert!(matches!(
        table.run_command(user_of(3), false, "/end"),
        CommandOutcome::Ok(_)
    ));
    assert_eq!(table.state().phase(), Phase::SheriffVoting);

    let (poll_id, plan) = table.open_poll().expect("选举 Poll");
    assert_eq!(plan.seats(), [2, 3]);
    // 候选人不能投票，选票只能投候选人：只有非候选人参投。
    let session = table.state().vote_spec().expect("竞选规则").session;
    let target = plan.seats().iter().position(|s| *s == 2).expect("2 号选项");
    assert!(
        !table.record_poll_answer(poll_id, user_of(2), &[target]),
        "上警候选人不能投上警票"
    );
    assert!(
        !table.record_button_vote(user_of(2), 3, Some(session)),
        "上警候选人点按钮也不能投上警票"
    );
    // P3：上警投票期间私聊 /vote 不能把已经打开的按钮票箱关掉。
    assert!(matches!(
        table.run_command(user_of(1), false, "/vote 2"),
        CommandOutcome::Ok(_)
    ));
    assert!(table.poll_open(), "上警投票期间 /vote 后票箱必须仍在");
    assert_eq!(table.current_votes(), vec![(1, 2)]);
    for seat in [1, 4, 5, 6, 7, 8, 9] {
        assert!(table.record_poll_answer(poll_id, user_of(seat), &[target]));
    }
    table.close_poll().expect("开票");
    assert_eq!(table.state().sheriff(), Some(2));
    assert_eq!(table.state().phase(), Phase::Speaking);
    assert!(
        table.render_board(None).contains("👑 2 号"),
        "{}",
        table.render_board(None)
    );
}
