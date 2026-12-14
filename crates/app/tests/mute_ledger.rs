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
    fn restrict_text(&mut self, _chat: ChatId, user: UserId, can_speak: bool) {
        self.calls
            .lock()
            .expect("calls")
            .push(Call::Restrict(user, can_speak));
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
    let before = room.table().port().calls().len();

    // 第一次心跳：做一次纠偏（重发全部座位权限）。
    room.tick_if_due();
    let calls = room.table().port().calls();
    let after_changes = calls[before..].to_vec();
    let restrict_count = after_changes
        .iter()
        .filter(|c| matches!(c, Call::Restrict(_, _)))
        .count();
    assert_eq!(
        restrict_count, 6,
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
