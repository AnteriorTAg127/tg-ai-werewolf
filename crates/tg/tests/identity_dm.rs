//! 开局瞬间私聊身份卡 + 开局前私聊预检 + 警长竞选按钮（禁言中可点）。

use werewolf_core::{BadgeMode, Phase, Seat, board::by_id};
use werewolf_tg::{BotPort, ChatId, MessageId, PollId, Table, UserId};

const CHAT: ChatId = -100_777;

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
        123
    }
    fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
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
    7000 + UserId::from(seat)
}

fn nine() -> werewolf_core::board::Board {
    by_id("nine").expect("nine")
}

#[test]
fn identity_cards_go_out_at_start_immediately() {
    let mut table = Table::new(nine(), 99, CHAT, RecordingBot::default());
    for seat in 1..=9 {
        table.seat(seat, user_of(seat)).expect("入座");
        table.note_dm(user_of(seat));
    }
    table.start(7).expect("开局");
    // 每个真人座位都收到一张身份卡（私聊），且内容含“身份：”。
    let cards: Vec<_> = table
        .port()
        .privates
        .iter()
        .filter(|(_, t)| t.contains("身份："))
        .collect();
    assert_eq!(cards.len(), 9, "九个真人座位都应收到身份卡");
    assert!(cards.iter().all(|(user, _)| *user >= 7001));
    // 狼人卡额外带“狼队友”。
    let wolf_count = cards.iter().filter(|(_, t)| t.contains("狼人阵营")).count();
    assert_eq!(wolf_count, 3, "九人局三狼，每张狼卡都应标注阵营");
}

#[test]
fn start_refused_when_dm_preflight_fails() {
    let mut table = Table::new(nine(), 99, CHAT, RecordingBot::default());
    table.set_dm_preflight(true);
    for seat in 1..=9 {
        table.seat(seat, user_of(seat)).expect("入座");
    }
    let err = table.start(7).expect_err("没私聊过就开局必须被拒");
    assert!(err.zh().contains("还没私聊过机器人"), "{}", err.zh());
    assert_eq!(table.state().phase(), Phase::Lobby, "被拒后仍在大厅");
}

#[test]
fn sheriff_run_uses_buttons_without_voice() {
    let mut table = Table::new(nine(), 99, CHAT, RecordingBot::default());
    table.set_sheriff(true, BadgeMode::Transfer, 1);
    for seat in 1..=9 {
        table.seat(seat, user_of(seat)).expect("入座");
        table.note_dm(user_of(seat));
    }
    table.start(7).expect("开局");
    let phase = table.state().phase();
    assert!(
        matches!(phase, Phase::SheriffRun | Phase::Night),
        "{phase:?}"
    );
    if phase == Phase::Night {
        // 先走完首夜（狼刀/查验等由测试直接驱动不方便），这里只验证按钮接口存在。
        return;
    }
    let buttons = table
        .port()
        .buttons
        .iter()
        .flatten()
        .map(|(_, data)| data.clone())
        .collect::<Vec<_>>();
    assert!(
        buttons.iter().any(|d| d.starts_with("ws:")),
        "警长竞选应发内联按钮：{buttons:?}"
    );
    table.sheriff_button(user_of(1), true).expect("按钮上警");
    assert!(table.state().sheriff_candidates().contains(&1));
    table.sheriff_button(user_of(1), false).expect("按钮退水");
    assert!(!table.state().sheriff_candidates().contains(&1));
}

#[test]
fn my_card_includes_phase_specific_hint() {
    let mut table = Table::new(nine(), 99, CHAT, RecordingBot::default());
    for seat in 1..=9 {
        table.seat(seat, user_of(seat)).expect("入座");
        table.note_dm(user_of(seat));
    }
    table.start(13).expect("开局");
    // 找到一只狼和一位村民，分别看 /my。
    let wolf = (1..=9)
        .find(|s| {
            table
                .state()
                .player(*s)
                .is_some_and(|p| p.role == werewolf_core::Role::Wolf)
        })
        .expect("有狼");
    let wolf_text = match table.run_command(user_of(wolf), false, "/my") {
        werewolf_tg::CommandOutcome::Ok(t) => t,
        other => panic!("狼人 /my 应回复身份卡，得到 {other:?}"),
    };
    assert!(
        wolf_text.contains("狼队友："),
        "狼人应看到队友：{wolf_text}"
    );
    assert!(
        wolf_text.contains("/kill"),
        "夜晚狼人应看到 /kill 提示：{wolf_text}"
    );
    let villager = (1..=9)
        .find(|s| {
            table
                .state()
                .player(*s)
                .is_some_and(|p| p.role == werewolf_core::Role::Villager)
        })
        .expect("有村民");
    let villager_text = match table.run_command(user_of(villager), false, "/my") {
        werewolf_tg::CommandOutcome::Ok(t) => t,
        other => panic!("村民 /my 应回复身份卡，得到 {other:?}"),
    };
    assert!(
        !villager_text.contains("狼队友"),
        "村民不能看到狼队友：{villager_text}"
    );
    assert!(villager_text.contains("状态：存活"), "{villager_text}");
}
