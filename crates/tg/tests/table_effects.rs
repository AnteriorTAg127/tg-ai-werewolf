//! 影子桌面效果日志：记录与回放必须一致，且回放不能污染真实效果日志。

use werewolf_core::{Action, Phase, Seat, board::by_id};
use werewolf_tg::{BotPort, ChatId, MessageId, PollId, Table, TableEffect, UserId};

const CHAT: ChatId = -100_777;

#[test]
fn shadow_is_send_for_async_workers() {
    fn assert_send<T: Send>() {}
    assert_send::<werewolf_tg::TableShadow>();
}

#[derive(Clone, Default)]
struct RecordingBot {
    texts: Vec<String>,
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
        77
    }

    fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
}

fn user_of(seat: Seat) -> UserId {
    9000 + UserId::from(seat)
}

fn new_table() -> Table<RecordingBot> {
    let mut table = Table::new(
        by_id("six").expect("six"),
        99,
        CHAT,
        RecordingBot::default(),
    );
    for seat in 1..=6 {
        table.seat(seat, user_of(seat)).expect("seat");
    }
    table
}

fn table_at_voting() -> Table<RecordingBot> {
    let mut table = new_table();
    table.start(11).expect("start");
    let mut guard = 0;
    while table.state().phase() == Phase::Night {
        table.advance().expect("advance night");
        guard += 1;
        assert!(guard < 20, "night did not finish");
    }
    while table.state().phase() == Phase::Speaking {
        table.advance().expect("advance speaking");
        guard += 1;
        assert!(guard < 40, "speaking did not finish");
    }
    assert_eq!(table.state().phase(), Phase::Voting);
    table.open_poll().expect("open poll");
    table
}

#[test]
fn shadow_speech_and_act_replay_to_same_state() {
    let mut table = new_table();
    table.start(7).expect("start");

    let mut shadow = table.shadow();
    shadow.begin_effects();
    let phase_before = shadow.state().phase();
    shadow.say_as(1, "影子里的发言");
    assert_eq!(shadow.state().phase(), phase_before, "Speech 不推进阶段");
    shadow
        .act(None, Action::Advance)
        .expect("advance in shadow");

    let effects = shadow.take_effects();
    assert_eq!(effects.len(), 2, "应记录 Speech 与 Act(Advance)");
    assert!(matches!(
        &effects[0],
        TableEffect::Speech { seat, text } if *seat == 1 && text == "影子里的发言"
    ));
    assert!(matches!(
        &effects[1],
        TableEffect::Act {
            actor: None,
            action: Action::Advance
        }
    ));
    assert!(shadow.take_effects().is_empty(), "取走后不再保留");

    let text_before = table.port().texts.len();
    for effect in &effects {
        table.apply_effect(effect).expect("replay effect");
    }
    assert_eq!(table.state().history(), shadow.state().history());
    assert_eq!(table.state().phase(), shadow.state().phase());
    assert!(
        table.port().texts[text_before..]
            .iter()
            .any(|text| text.contains("💬 1 号：影子里的发言"))
    );
}

#[test]
fn shadow_vote_effect_replays_and_does_not_rec_log() {
    let mut table = table_at_voting();
    let round_no = table.round_no();
    let session = table.state().vote_spec().expect("vote spec").session;

    let mut shadow = table.shadow();
    shadow.begin_effects();
    assert!(shadow.record_poll_answer_seat(2, &[0], None));
    let effects = shadow.take_effects();
    assert_eq!(effects.len(), 1, "只应记录一条 Vote");
    let vote = &effects[0];
    assert!(
        matches!(
            vote,
            TableEffect::Vote {
                seat,
                choices,
                poll_id: Some(77),
                session: effect_session,
                round_no: effect_round,
            } if *seat == 2
                && choices == &vec![0]
                && *effect_session == session
                && *effect_round == round_no
        ),
        "票箱元数据应带 poll_id/session/round_no: {vote:?}"
    );

    table.begin_effects();
    table.apply_effect(vote).expect("replay vote");
    assert!(
        table.take_effects().is_empty(),
        "apply_effect 回放时不应再次记录效果"
    );
    assert_eq!(table.current_votes(), shadow.current_votes());
    assert_eq!(
        table.state().vote_spec().expect("vote spec").session,
        session
    );

    let mut stale = vote.clone();
    if let TableEffect::Vote { poll_id, .. } = &mut stale {
        *poll_id = Some(999);
    }
    assert!(table.apply_effect(&stale).is_err(), "旧票箱 id 应被拒绝");
}
