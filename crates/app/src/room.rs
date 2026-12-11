//! 房间（一场对局）的 actor 循环。
//!
//! 线程模型：每个群一个 `Room`，跑在独立阻塞线程上；teloxide 的 async 任务只负责
//! 把 [`RoomCmd`] 投递进来、把 [`Table`] 的输出发出去（`Table` 内部通过 [`BotPort`] 同步发）。
//! 这样「同步主持层」与「async IO」彻底分离，见 `crates/tg/src/telegram.rs` 的模块注释。

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

use werewolf_core::{Board, Seat};
use werewolf_tg::{
    AdminPlayerPolicy, BotPort, ChatId, CommandOutcome, PollId, PollPlan, Table, UserId,
};

/// 投递给房间的消息。
#[derive(Clone, Debug)]
pub enum RoomCmd {
    /// 群里的一条文本消息（`is_admin` 由 async 侧查 `getChatMember` 后透传）。
    Text {
        /// 发送者。
        user: UserId,
        /// 是否为群管理员（决定 `/start`、`/kick` 权限）。
        is_admin: bool,
        /// 原文。
        text: String,
    },
    /// 一条 `PollAnswer`。
    PollAnswer {
        /// 投票者。
        user: UserId,
        /// 选中的选项下标（空 = 撤票）。
        choices: Vec<usize>,
    },
    /// 深链入座（私聊 `/start join_<chat>_<seat>`）。
    JoinLink {
        /// 玩家。
        user: UserId,
        /// 指定座位（`None` 自动分配）。
        seat: Option<Seat>,
    },
    /// 优雅关闭。
    Close,
}

/// 房间对一条消息的处理结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomReply {
    /// 命令处理完毕（回复已由主持层私聊发出）。
    Command(CommandOutcome),
    /// 深链入座成功。
    Seated(Seat),
    /// 深链入座被拒（原因已私聊）。
    SeatRefused(String),
    /// 投票被接受。
    VoteAccepted,
    /// 投票被拒。
    VoteRejected,
    /// 房间关闭。
    Closed,
}

/// 一场对局。
pub struct Room<P: BotPort> {
    table: Table<P>,
}

impl<P: BotPort> Room<P> {
    /// 用板子、群、端口创建大厅（尚未开局）。
    #[must_use]
    pub fn new(board: Board, chat: ChatId, admin_policy: AdminPlayerPolicy, port: P) -> Self {
        let mut table = Table::new(board, 0, chat, port);
        table.set_admin_policy(admin_policy);
        Room { table }
    }

    /// 处理一条消息；返回 `None` 表示该关闭房间。
    pub fn handle(&mut self, cmd: RoomCmd) -> Option<RoomReply> {
        match cmd {
            RoomCmd::Text {
                user,
                is_admin,
                text,
            } => Some(RoomReply::Command(
                self.table.run_command(user, is_admin, &text),
            )),
            RoomCmd::PollAnswer { user, choices } => {
                Some(if self.table.record_poll_answer(user, &choices) {
                    RoomReply::VoteAccepted
                } else {
                    RoomReply::VoteRejected
                })
            }
            RoomCmd::JoinLink { user, seat } => Some(match self.table.join_as_player(user, seat) {
                Ok(seat) => {
                    self.table
                        .say_private(user, &format!("已入座 {seat} 号，开局后请遵守发言规则。"));
                    RoomReply::Seated(seat)
                }
                Err(reason) => {
                    self.table.say_private(user, &reason);
                    RoomReply::SeatRefused(reason)
                }
            }),
            RoomCmd::Close => None,
        }
    }

    /// 只读访问牌桌（测试、面板、持久化快照用）。
    #[must_use]
    pub fn table(&self) -> &Table<P> {
        &self.table
    }

    /// 可变访问牌桌（计时器、管理员面板用）。
    pub fn table_mut(&mut self) -> &mut Table<P> {
        &mut self.table
    }

    /// 发起当前阶段的 Poll（若有）；返回 `(poll id, 选项表)`。
    pub fn open_poll(&mut self) -> Option<(PollId, PollPlan)> {
        self.table.open_poll()
    }

    /// 关闭并结算当前 Poll。
    ///
    /// # Errors
    /// 无进行中的投票，或引擎拒绝结算。
    pub fn close_poll(
        &mut self,
    ) -> Result<Vec<werewolf_core::GameEvent>, werewolf_core::GameError> {
        self.table.close_poll()
    }
}

/// 房间的外部句柄（async 侧持有）。
#[derive(Clone, Debug)]
pub struct RoomHandle {
    tx: Sender<RoomCmd>,
}

impl RoomHandle {
    /// 投递一条消息；房间线程已退出时返回 `false`。
    #[must_use]
    pub fn send(&self, cmd: RoomCmd) -> bool {
        self.tx.send(cmd).is_ok()
    }

    /// 投递 [`RoomCmd::Close`]（忽略失败）。
    pub fn close(&self) {
        let _ = self.tx.send(RoomCmd::Close);
    }
}

/// 在独立线程上启动房间循环。
///
/// 线程在收到 [`RoomCmd::Close`] 或全部发送端释放后退出。
pub fn spawn_room<P>(
    board: Board,
    chat: ChatId,
    admin_policy: AdminPlayerPolicy,
    port: P,
) -> (RoomHandle, JoinHandle<()>)
where
    P: BotPort + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name(format!("room-{chat}"))
        .spawn(move || {
            let mut room = Room::new(board, chat, admin_policy, port);
            run_loop(&mut room, &rx);
        })
        .expect("无法创建房间线程");
    (RoomHandle { tx }, handle)
}

fn run_loop<P: BotPort>(room: &mut Room<P>, rx: &Receiver<RoomCmd>) {
    while let Ok(cmd) = rx.recv() {
        if room.handle(cmd).is_none() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use werewolf_tg::{BotPort, ChatId, MessageId, PollId};

    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Call {
        Text(ChatId, String),
        Private(UserId, String),
        Restrict(ChatId, UserId, bool),
        Delete(ChatId, MessageId),
        Poll(String),
        StopPoll(PollId),
    }

    #[derive(Clone, Default)]
    struct RecordingBot {
        calls: Arc<Mutex<Vec<Call>>>,
    }

    impl RecordingBot {
        fn calls(&self) -> Vec<Call> {
            self.calls.lock().expect("lock").clone()
        }
    }

    impl BotPort for RecordingBot {
        fn send_text(&mut self, chat: ChatId, text: &str) {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::Text(chat, text.to_string()));
        }
        fn send_private(&mut self, user: UserId, text: &str) {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::Private(user, text.to_string()));
        }
        fn restrict_text(&mut self, chat: ChatId, user: UserId, can_speak: bool) {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::Restrict(chat, user, can_speak));
        }
        fn delete_message(&mut self, chat: ChatId, message_id: MessageId) {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::Delete(chat, message_id));
        }
        fn create_poll(&mut self, _chat: ChatId, question: &str, _options: &[String]) -> PollId {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::Poll(question.to_string()));
            42
        }
        fn stop_poll(&mut self, _chat: ChatId, poll_id: PollId) {
            self.calls
                .lock()
                .expect("lock")
                .push(Call::StopPoll(poll_id));
        }
    }

    #[test]
    fn deep_link_seats_then_commands_work() {
        let bot = RecordingBot::default();
        let mut room = Room::new(
            werewolf_core::by_id("nine").expect("nine"),
            -100,
            AdminPlayerPolicy::Reject,
            bot.clone(),
        );
        assert_eq!(
            room.handle(RoomCmd::JoinLink {
                user: 501,
                seat: Some(3)
            }),
            Some(RoomReply::Seated(3))
        );
        assert_eq!(room.table().seat_of(501), Some(3));
        // 重复入座被拒。
        assert!(matches!(
            room.handle(RoomCmd::JoinLink {
                user: 501,
                seat: Some(4)
            }),
            Some(RoomReply::SeatRefused(_))
        ));
        // 开局后深链拒绝。
        for (user, seat) in [
            (502, 1),
            (503, 2),
            (504, 4),
            (505, 5),
            (506, 6),
            (507, 7),
            (508, 8),
            (509, 9),
        ] {
            assert_eq!(
                room.handle(RoomCmd::JoinLink {
                    user,
                    seat: Some(seat)
                }),
                Some(RoomReply::Seated(seat))
            );
        }
        assert!(room.table_mut().start(7).is_ok());
        assert!(matches!(
            room.handle(RoomCmd::JoinLink {
                user: 510,
                seat: None
            }),
            Some(RoomReply::SeatRefused(_))
        ));
        let private = bot
            .calls()
            .into_iter()
            .filter(|c| matches!(c, Call::Private(user, _) if *user == 501))
            .count();
        assert_eq!(private, 2, "入座回执 + 重复入座原因都应私聊");
    }

    #[test]
    fn close_stops_loop_and_text_commands_reach_table() {
        let bot = RecordingBot::default();
        let (handle, join) = {
            let board = werewolf_core::by_id("six").expect("six");
            let (tx, rx) = mpsc::channel();
            let handle = RoomHandle { tx };
            let join = std::thread::spawn(move || {
                let mut room = Room::new(
                    board,
                    -7,
                    AdminPlayerPolicy::Reject,
                    RecordingBot::default(),
                );
                run_loop(&mut room, &rx);
            });
            (handle, join)
        };
        assert!(handle.send(RoomCmd::Text {
            user: 1,
            is_admin: false,
            text: "/help".to_string()
        }));
        handle.close();
        join.join().expect("房间线程退出");
        // 线程退出后 send 失败。
        assert!(!handle.send(RoomCmd::Close));
        drop(bot);
    }

    #[test]
    fn poll_answers_need_an_open_poll() {
        let bot = RecordingBot::default();
        let mut room = Room::new(
            werewolf_core::by_id("nine").expect("nine"),
            -100,
            AdminPlayerPolicy::Reject,
            bot,
        );
        assert_eq!(
            room.handle(RoomCmd::PollAnswer {
                user: 1,
                choices: vec![0]
            }),
            Some(RoomReply::VoteRejected)
        );
    }
}
