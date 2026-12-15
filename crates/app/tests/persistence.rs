//! M3 验收（P2）：杀进程重启后从快照续跑，并且**不重放事件**、**不刷屏**
//! （`docs/PLAN.md` M3 / `docs/TESTVECTORS.md` §7）。

use std::sync::Arc;

use werewolf_app::RoomCmd;
use werewolf_app::room::{Room, Timings};
use werewolf_core::{Action, Phase, Role, Seat, board::Board};
use werewolf_store::Store;
use werewolf_tg::{BotPort, ChatId, MessageId, PollId, UserId};

const CHAT: ChatId = -100_888;

#[derive(Clone, Debug, Default)]
struct RecordingBot {
    texts: Vec<String>,
    privates: Vec<String>,
    restricts: Vec<(UserId, bool)>,
}

impl BotPort for RecordingBot {
    fn send_text(&mut self, _chat: ChatId, text: &str) -> Option<werewolf_tg::MessageId> {
        self.texts.push(text.to_string());
        Some(self.texts.len() as werewolf_tg::MessageId)
    }
    fn send_private(&mut self, _user: UserId, text: &str) -> bool {
        self.privates.push(text.to_string());
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, user: UserId, can_speak: bool) -> bool {
        self.restricts.push((user, can_speak));
        true
    }

    fn delete_message(&mut self, _chat: ChatId, _message_id: MessageId) {}
    fn create_poll(&mut self, _chat: ChatId, _q: &str, _o: &[String]) -> PollId {
        1
    }
    fn stop_poll(&mut self, _chat: ChatId, _poll: PollId) {}
}

fn board() -> Board {
    werewolf_core::board::by_id("six").expect("six 板子")
}

fn user_of(seat: Seat) -> UserId {
    2000 + UserId::from(seat)
}

fn seat_of_role(room: &Room<RecordingBot>, role: Role) -> Seat {
    room.table()
        .state()
        .players()
        .iter()
        .find(|p| p.role == role)
        .expect("有该角色")
        .seat
}

#[test]
fn resume_after_restart_keeps_state_and_does_not_replay() {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let mut room = Room::with_timings(
        board(),
        CHAT,
        werewolf_app::AdminPlayerPolicy::Reject,
        RecordingBot::default(),
        Timings::uniform(1_000),
    );
    room.attach(Arc::clone(&store));
    for seat in 1..=6 {
        room.table_mut().seat(seat, user_of(seat)).expect("入座");
        room.table_mut().note_dm(user_of(seat));
    }
    room.table_mut().start(11).expect("开局");

    let wolves: Vec<Seat> = room
        .table()
        .state()
        .players()
        .iter()
        .filter(|p| p.role == Role::Wolf)
        .map(|p| p.seat)
        .collect();
    let seer = seat_of_role(&room, Role::Seer);
    let victim = room
        .table()
        .state()
        .players()
        .iter()
        .find(|p| p.role == Role::Witch)
        .expect("witch")
        .seat;
    for wolf in &wolves {
        room.table_mut()
            .act(
                Some(*wolf),
                Action::WolfKill {
                    seat: *wolf,
                    target: Some(victim),
                },
            )
            .expect("狼刀");
    }
    room.table_mut()
        .act(
            Some(seer),
            Action::SeerCheck {
                seat: seer,
                target: wolves[0],
            },
        )
        .expect("查验");
    // 夜内分段：空过剩余夜段直到天亮。
    let mut guard = 0;
    while room.table().state().phase() == Phase::Night {
        room.table_mut()
            .act(None, Action::Advance)
            .expect("夜段推进");
        guard += 1;
        assert!(guard < 10, "夜段推进卡住");
    }
    assert!(
        matches!(room.table().state().phase(), Phase::Dawn | Phase::LastWords),
        "夜里死人后进入天亮/尸检，实际 {:?}",
        room.table().state().phase()
    );

    let before = room.table().state();
    let history: Vec<Action> = before.history().to_vec();
    let phase_before = before.phase();
    let day_before = before.day();
    let deaths_before = before.players().iter().filter(|p| !p.alive).count();

    // 触发一次持久化（房间线程里每个命令/超时后都会做同样的事）。
    room.handle(RoomCmd::Text {
        user: user_of(1),
        is_admin: false,
        text: "状态".to_string(),
    });
    let snapshot = store
        .latest_for_chat(CHAT)
        .expect("快照已落库")
        .expect("有快照行");
    let game_id = snapshot.game_id.clone();
    assert!(!snapshot.actions.is_empty());
    let events_before = store.events(&game_id).expect("events");
    assert!(!events_before.is_empty(), "事件已增量落库");
    assert!(
        events_before.windows(2).all(|w| w[0].0 < w[1].0),
        "seq 单调"
    );

    // —— 模拟进程被杀：丢掉 room，从库恢复 ——
    drop(room);
    let restore = werewolf_app::room::restore_from_store(&store, CHAT).expect("有未完成局");
    let mut room = Room::restored(
        Timings::uniform(1_000),
        werewolf_app::AdminPlayerPolicy::Reject,
        CHAT,
        RecordingBot::default(),
        restore,
    );
    room.attach(Arc::clone(&store));
    let after = room.table().state();
    assert_eq!(after.phase(), phase_before);
    assert_eq!(after.day(), day_before);
    assert_eq!(
        after.players().iter().filter(|p| !p.alive).count(),
        deaths_before
    );
    assert_eq!(after.history(), history.as_slice(), "动作历史完整");

    // 恢复不重放旧事件：只看到当前阶段重新对齐权限，没有「天黑请闭眼」之类的旧播报。
    let bot = room.table().port();
    assert!(
        bot.texts.is_empty(),
        "恢复不刷旧播报，实际 {} 条：{:?}",
        bot.texts.len(),
        bot.texts
    );
    assert!(!bot.restricts.is_empty(), "恢复后按当前阶段重新对齐发言权");

    // 恢复后还能继续跑：天亮流程 → 发言 → 投票。
    room.table_mut().act(None, Action::Advance).expect("推进");
    room.handle(RoomCmd::Text {
        user: user_of(2),
        is_admin: false,
        text: "状态".to_string(),
    });
    assert_eq!(
        room.snapshot().game_id,
        game_id,
        "恢复后必须续写原 game_id，不能换行"
    );
    let events_after = store.events(&game_id).expect("events");
    assert!(events_after.len() >= events_before.len(), "事件不丢");
    assert_eq!(
        events_after[0].0, events_before[0].0,
        "续跑从已有 seq 之后继续，不重复写"
    );
    assert_eq!(room.table().state().phase(), Phase::Speaking, "进入发言");
    for _ in 0..12 {
        if room.table().state().phase() == Phase::Voting {
            break;
        }
        room.table_mut().act(None, Action::Advance).expect("推进");
    }
    assert_eq!(
        room.table().state().phase(),
        Phase::Voting,
        "发言轮转后进入投票"
    );
}

#[test]
fn finished_games_are_not_resumed() {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let mut room = Room::with_timings(
        board(),
        CHAT,
        werewolf_app::AdminPlayerPolicy::Reject,
        RecordingBot::default(),
        Timings::uniform(1_000),
    );
    for seat in 1..=6 {
        room.table_mut().seat(seat, user_of(seat)).expect("入座");
        room.table_mut().note_dm(user_of(seat));
    }
    room.table_mut().start(3).expect("开局");
    // 直接把阶段改成 finished：持久化一行 finished 快照。
    let mut snapshot = room.snapshot();
    snapshot.phase = "finished".to_string();
    store.save(&snapshot).expect("save");
    assert!(
        werewolf_app::room::restore_from_store(&store, CHAT).is_none(),
        "已结束的局不再恢复"
    );
}

#[test]
fn second_round_gets_its_own_history_row() {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let mut room = Room::with_timings(
        board(),
        CHAT,
        werewolf_app::AdminPlayerPolicy::Reject,
        RecordingBot::default(),
        Timings::uniform(1_000),
    );
    room.attach(Arc::clone(&store));
    for seat in 1..=6 {
        room.table_mut().seat(seat, user_of(seat)).expect("入座");
        room.table_mut().note_dm(user_of(seat));
    }
    room.table_mut().start(11).expect("开局");
    let wolf = seat_of_role(&room, Role::Wolf);
    let mut guard = 0;
    while room.table().state().phase() != Phase::Finished && guard < 60 {
        guard += 1;
        if room.table().state().phase() == Phase::Night {
            if let Some(victim) = room
                .table()
                .state()
                .players()
                .iter()
                .find(|p| p.alive && p.role != Role::Wolf)
                .map(|p| p.seat)
            {
                let _ = room.table_mut().act(
                    None,
                    Action::WolfKill {
                        seat: wolf,
                        target: Some(victim),
                    },
                );
            }
        }
        let _ = room.table_mut().act(None, Action::Advance);
    }
    assert_eq!(
        room.table().state().phase(),
        Phase::Finished,
        "第一局要结束"
    );
    // 触发一次持久化（真实房间里每个命令后都会 persist）。
    room.handle(RoomCmd::Text {
        user: user_of(1),
        is_admin: false,
        text: "状态".to_string(),
    });
    let history = store.for_chat(CHAT).expect("历史");
    assert_eq!(history.len(), 1, "第一局一行");
    let first_id = history[0].game_id.clone();

    // 原班人马直接 /start 开第二局。
    room.handle(RoomCmd::Text {
        user: user_of(1),
        is_admin: true,
        text: "/start".to_string(),
    });
    assert_eq!(room.table().state().phase(), Phase::Night, "第二局已开始");
    room.handle(RoomCmd::Text {
        user: user_of(1),
        is_admin: false,
        text: "状态".to_string(),
    });
    let history = store.for_chat(CHAT).expect("历史");
    assert_eq!(history.len(), 2, "第二局必须新增一行，而不是覆盖第一局");
    assert!(
        history.iter().all(|row| !row.game_id.is_empty()),
        "每局都要有独立 game_id"
    );
    assert_ne!(history[0].game_id, first_id, "最新一局换了 id");
    assert!(
        !store.events(&first_id).expect("第一局事件").is_empty(),
        "第一局事件仍保留"
    );
    let second_id = room.snapshot().game_id;
    assert!(
        store
            .game_config(&second_id)
            .expect("config read")
            .is_some(),
        "第二局必须写入冻结配置"
    );
    assert!(
        store
            .game_runtime(&second_id)
            .expect("runtime read")
            .is_some(),
        "第二局必须写入运行期元数据"
    );
    assert!(
        !store.events(&second_id).expect("第二局事件").is_empty(),
        "第二局事件写入自己的 game_id"
    );
    // P4：重启恢复后局次不能回退到 1，否则更早一局的旧投票按钮可能与新局碰撞。
    let round_before = room.table().round_no();
    assert!(round_before >= 2, "第二局应有独立的 round_no");
    drop(room);
    let restore = werewolf_app::room::restore_from_store(&store, CHAT).expect("第二局可恢复");
    assert_eq!(
        restore.runtime.as_ref().map(|runtime| runtime.round_no),
        Some(round_before),
        "局次必须随运行期元数据落盘"
    );
    let mut restored = Room::restored(
        Timings::uniform(1_000),
        werewolf_app::AdminPlayerPolicy::Reject,
        CHAT,
        RecordingBot::default(),
        restore,
    );
    assert_eq!(
        restored.table().round_no(),
        round_before,
        "恢复后的局次不得重置为 1"
    );
    assert!(
        !restored.table_mut().record_button_vote_round(
            user_of(1),
            2,
            Some(1),
            round_before.saturating_sub(1),
        ),
        "重启后上一局的旧投票按钮仍必须被拒绝"
    );
}
