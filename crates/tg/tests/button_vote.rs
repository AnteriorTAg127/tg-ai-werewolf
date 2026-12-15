//! 选项超过 10（12 人局首日 / 竞选候选 >10）时改用内联按钮计票的端到端用例。

use werewolf_core::{Phase, Seat, board::by_id};
use werewolf_tg::{BotPort, ChatId, MessageId, PollId, Table, UserId};

const CHAT: ChatId = -100_555;

#[derive(Clone, Default)]
struct RecordingBot {
    texts: Vec<String>,
    buttons: Vec<Vec<(String, String)>>,
    privates: Vec<(UserId, String)>,
}

impl BotPort for RecordingBot {
    fn send_text(&mut self, _chat: ChatId, text: &str) -> Option<MessageId> {
        self.texts.push(text.to_string());
        Some(1)
    }
    fn send_private(&mut self, user: UserId, text: &str) -> bool {
        self.privates.push((user, text.to_string()));
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, _user: UserId, _can_speak: bool) -> bool {
        true
    }
    fn delete_message(&mut self, _chat: ChatId, _message_id: MessageId) {}
    fn create_poll(&mut self, _chat: ChatId, _question: &str, _options: &[String]) -> PollId {
        panic!("12 人局不应创建原生 Poll");
    }
    fn stop_poll(&mut self, _chat: ChatId, poll_id: PollId) {
        assert_ne!(poll_id, 0, "按钮票没有 Poll 可关");
    }
    fn send_buttons(
        &mut self,
        _chat: ChatId,
        text: &str,
        buttons: &[(String, String)],
    ) -> Option<MessageId> {
        self.texts.push(text.to_string());
        self.buttons.push(buttons.to_vec());
        Some(9)
    }
}

fn user_of(seat: Seat) -> UserId {
    9000 + UserId::from(seat)
}

#[test]
fn twelve_player_vote_falls_back_to_buttons() {
    let mut table = Table::new(
        by_id("twelve_guard").expect("12 人板"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    for seat in 1..=12 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    table.start(7).expect("开局");
    // 首夜无刀：空过夜内所有分段 → 天亮 → 直接发言 → 投票
    let mut guard = 0;
    while table.state().phase() == Phase::Night {
        table.advance().expect("夜段推进");
        guard += 1;
        assert!(guard < 10, "夜段推进卡住");
    }
    while table.state().phase() == Phase::Speaking {
        table.advance().expect("发言推进");
    }
    assert_eq!(table.state().phase(), Phase::Voting);
    let (poll_id, plan) = table.open_poll().expect("按钮投票");
    let session = table.state().vote_spec().expect("投票规则").session;
    assert_eq!(poll_id, 0, "无原生 Poll");
    assert_eq!(plan.len(), 12);
    let bot = table.port();
    assert_eq!(bot.buttons.len(), 1, "发了一组按钮");
    assert_eq!(bot.buttons[0].len(), 12);
    assert_eq!(bot.buttons[0][4].0, "5 号");
    assert_eq!(
        bot.buttons[0][4].1,
        format!("wv:{CHAT}:5:{session}:{}", table.round_no())
    );

    assert!(table.record_button_vote(user_of(3), 5, Some(session)));
    assert!(
        !table.record_button_vote(user_of(3), 13, Some(session)),
        "13 号不在候选里"
    );
    // 改票覆盖旧票
    assert!(table.record_button_vote(user_of(3), 6, Some(session)));
    let events = table.close_poll().expect("开票");
    assert!(
        events.iter().any(|e| e.text.contains("6 号被放逐")),
        "{events:?}"
    );
    assert!(
        table
            .port()
            .texts
            .iter()
            .any(|t| t.contains("投票结果：3→6")),
        "按钮票补发公开计票小结"
    );
    // 非法按钮的提示走私聊，不吵群
    assert!(
        table
            .port()
            .privates
            .iter()
            .any(|(u, t)| *u == user_of(3) && t.contains("不在本次投票候选"))
    );
}
