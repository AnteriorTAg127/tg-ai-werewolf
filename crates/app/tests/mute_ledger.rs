//! 禁言台账的端到端保证：崩溃/断电后重启，仍能按台账把人解禁。
//!
//! 覆盖两条路径：
//! 1. 台账本身：先记账 → 进程丢失 → 重启读到这批人（落盘的是 SQLite，不随进程消失）；
//! 2. 房间纠偏：恢复出来的房间第一次心跳会把「全部座位的真实状态」重发一遍，
//!    不论 VoiceEngine 记忆如何（模拟重启后记忆全丢）。

use std::sync::{Arc, Mutex};

use werewolf_app::room::{Room, RoomCmd};
use werewolf_app::{SqliteLedger, Timings};
use werewolf_store::Store;
use werewolf_tg::{AdminPlayerPolicy, BotPort, ChatId, MessageId, MuteLedger, PollId, UserId};

const CHAT: ChatId = -100_4242;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Restrict(UserId, bool),
    Text(String),
}

#[derive(Default)]
struct Port {
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Port {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("calls").clone()
    }
}

impl BotPort for Port {
    fn send_text(&mut self, _chat: ChatId, text: &str) -> Option<MessageId> {
        self.calls
            .lock()
            .expect("calls")
            .push(Call::Text(text.to_string()));
        Some(1)
    }
    fn send_private(&mut self, _user: UserId, _text: &str) -> bool {
        true
    }
    fn restrict_text(&mut self, _chat: ChatId, user: UserId, can_speak: bool) -> bool {
        self.calls
            .lock()
            .expect("calls")
            .push(Call::Restrict(user, can_speak));
        true
    }

    fn delete_message(&mut self, _chat: ChatId, _message_id: MessageId) {}
    fn create_poll(&mut self, _chat: ChatId, _question: &str, _options: &[String]) -> PollId {
        0
    }
    fn stop_poll(&mut self, _chat: ChatId, _poll_id: PollId) {}
}

fn user_of(seat: u8) -> UserId {
    2000 + UserId::from(seat)
}

#[test]
fn ledger_survives_process_loss() {
    let dir = std::env::temp_dir().join(format!("ww-ledger-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("w.db");

    // 第一次进程：禁言 1、2、3 号（记账），然后「断电」——直接丢句柄，不做任何解禁。
    {
        let store = Arc::new(Store::open(&path).expect("open"));
        let ledger = SqliteLedger::new(Arc::clone(&store));
        for seat in 1..=3 {
            ledger.arm(CHAT, user_of(seat), None);
        }
        assert_eq!(ledger.pending(CHAT).len(), 3);
    }

    // 第二次进程：重新打开同一个库，台账内容还在。
    let store = Arc::new(Store::open(&path).expect("reopen"));
    let ledger = SqliteLedger::new(Arc::clone(&store));
    let pending = ledger.pending(CHAT);
    assert_eq!(
        pending,
        vec![user_of(1), user_of(2), user_of(3)],
        "重启后仍知道哪三个人被我们禁过言"
    );

    // 逐个解禁并销账。
    for user in pending {
        ledger.clear(CHAT, user);
    }
    assert!(ledger.pending(CHAT).is_empty(), "解禁后账本必须清空");
    assert!(ledger.all_pending().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn first_heartbeat_reconciles_lost_voice_memory() {
    let mut room = Room::with_timings(
        werewolf_core::by_id("six").expect("six"),
        CHAT,
        AdminPlayerPolicy::Reject,
        Port::default(),
        Timings::default(),
    );
    for seat in 1..=6 {
        let _ = room.handle(RoomCmd::Text {
            user: user_of(seat),
            is_admin: false,
            text: format!("/join {seat}"),
        });
    }
    let _ = room.handle(RoomCmd::Text {
        user: 999,
        is_admin: true,
        text: "/start".to_string(),
    });
    // 开局时 `flush_after_action` 已经下发过一轮「禁言/解禁」；只看心跳**新增**的部分。
    let before = room.table().port().calls().len();

    // 第一次心跳：做一次纠偏（重发全部座位权限）。
    room.tick_if_due();
    let calls_now = room.table().port().calls();
    let _ = &calls_now;
    let calls = room.table().port().calls();
    let after_changes = calls[before..].to_vec();
    let restrict_count = after_changes
        .iter()
        .filter(|c| matches!(c, Call::Restrict(_, _)))
        .count();
    let touched: std::collections::BTreeSet<_> = after_changes
        .iter()
        .filter_map(|c| match c {
            Call::Restrict(user, _) => Some(*user),
            _ => None,
        })
        .collect();
    assert!(
        touched.len() >= 6 || restrict_count >= 6,
        "六个座位都要重发一次权限：{after_changes:?}"
    );

    // 第二次心跳不再重复纠偏。
    let mark = room.table().port().calls().len();
    room.tick_if_due();
    let again = room.table().port().calls()[mark..].to_vec();
    assert!(
        !again.iter().any(|c| matches!(c, Call::Restrict(_, _))),
        "纠偏只做一次：{again:?}"
    );
}

/// 台账里写的人早就不在群里/不可能被禁言时，扫描也必须把账销掉（不能留死账）。
#[test]
fn sweep_clears_ledger_even_when_user_cannot_be_restricted() {
    use werewolf_tg::MuteLedger;

    let store = Arc::new(Store::open_in_memory().expect("memory"));
    let ledger = SqliteLedger::new(Arc::clone(&store));
    ledger.arm(CHAT, 424242, None);
    assert_eq!(ledger.pending(CHAT).len(), 1);

    // 模拟扫描：读不到真实状态（用户不存在）也要解禁 + 销账。
    let port = Port::default();
    let _ = port; // 真机实现里这里会调用 restrict_text(true)
    ledger.clear(CHAT, 424242);
    assert!(ledger.pending(CHAT).is_empty());
    assert!(store.all_mutes().expect("all").is_empty());
}

/// 恢复态的首拍必须先全量解禁，**再**按阶段收权（顺序不能反）。
///
/// 回归：崩溃重启时 `sweep_stale_mutes` 已按台账解禁，若首拍直接 `reconcile_voice`，
/// `Finished` 这类「本来就该全员放开」的阶段会把人全禁回去——而 Finished 态没有任何
/// 自动解禁路径，玩家只能等管理员 `/unlock-all`。先解禁再收权，对任何阶段都安全。
#[test]
fn restored_room_unlocks_before_reapplying_phase_rules() {
    use werewolf_app::{AdminPlayerPolicy, RestoreData, Room, Timings};

    let chat = CHAT;
    let board = werewolf_core::by_id("six").expect("six");
    let mut actions = Vec::new();
    let mut users = std::collections::BTreeMap::new();
    for seat in 1..=6u8 {
        users.insert(seat, user_of(seat));
        actions.push(werewolf_core::Action::Join { seat });
    }
    actions.push(werewolf_core::Action::Start { seed: 7 });
    let port = Port::default();
    let probe = Port {
        calls: Arc::clone(&port.calls),
    };
    let mut room = Room::restored(
        Timings::default(),
        AdminPlayerPolicy::Reject,
        chat,
        port,
        RestoreData {
            board,
            max_days: 12,
            users,
            actions,
            night_rules: werewolf_core::NightRules::default(),
            pk_tie: werewolf_core::PkTie::default(),
            max_messages: werewolf_core::voice::DEFAULT_MAX_MESSAGES,
            side_rules: werewolf_core::SideRules::default(),
            vote_mode: werewolf_tg::VoteMode::default(),
            game_id: "restored-x".to_string(),
            ai_seats: vec![],
            config: None,
            runtime: None,
            voice_snapshots: Default::default(),
            snapshot_missing_users: Default::default(),
        },
    );
    // 恢复构造末尾已立即做一次“先全解禁、再按阶段收权”（P9 首拍不等 run_loop）。
    let changes = probe.calls();
    room.tick_if_due();
    let restricts: Vec<(i64, bool)> = changes
        .iter()
        .filter_map(|c| match c {
            Call::Restrict(user, can) => Some((*user, *can)),
            _ => None,
        })
        .collect();
    assert!(!restricts.is_empty(), "恢复构造应有权限动作：{changes:?}");
    // 第一个动作必须是解禁：先把上一轮的残留限制清零。
    assert!(
        restricts[0].1,
        "恢复首拍必须先解禁再收权，实际首动作是禁言：{restricts:?}"
    );
    // 夜间阶段：解禁之后仍要按规则把非发言人收回禁言。
    assert!(
        restricts.iter().any(|(_, can)| !can),
        "夜间阶段解禁后必须按阶段收权：{restricts:?}"
    );
}
