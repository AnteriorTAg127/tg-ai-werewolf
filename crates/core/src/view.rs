//! 可见性与视角隔离：**结构体字段全私有**，外部只能经构造器拿到 [`Perspective`]，
//! 因此「把私密信息渲染给不该看的人」在类型层面就写不出来（`docs/PLAN.md` D7 / M1 验收）。
//!
//! 隔离演示（故意泄露，编译即失败）：
//!
//! ```compile_fail
//! use werewolf_core::view::Perspective;
//! let judge = Perspective::judge();
//! let leaked = judge.seat; // 字段私有：E0616
//! ```
//!
//! ```compile_fail
//! use werewolf_core::view::{Perspective, Visibility};
//! // 构造器不公开私有字段，无法伪造「我是这只狼」
//! let fake = Perspective {
//!     seat: Some(1),
//!     role: Some(werewolf_core::role::Role::Wolf),
//!     is_judge: false,
//! };
//! ```

use serde::{Deserialize, Serialize};

use crate::role::{Role, Seat};

/// 一条信息的可见范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// 群里所有人都可见（含观众）
    Public,
    /// 仅该座位可见（私聊/仅其可见的临时消息）
    Seat(Seat),
    /// 仅狼人阵营可见（含已出局狼？——不含，见 `RULES.md` §10）
    Wolves,
    /// 仅法官后台可见（面板、日志）
    Judge,
}

/// 视角。**字段私有**，只能由 [`Perspective::public`] / [`Perspective::player`] /
/// [`Perspective::judge`] / [`Perspective::panel_as`] 构造。
#[derive(Debug, Clone, Copy)]
pub struct Perspective {
    seat: Option<Seat>,
    role: Option<Role>,
    is_judge: bool,
}

impl Perspective {
    /// 公开视角（群内普通成员、观众）。
    pub const fn public() -> Self {
        Perspective {
            seat: None,
            role: None,
            is_judge: false,
        }
    }

    /// 玩家视角：知道自己是谁。
    pub const fn player(seat: Seat, role: Role) -> Self {
        Perspective {
            seat: Some(seat),
            role: Some(role),
            is_judge: false,
        }
    }

    /// 法官视角：能看到全部私密信息（机器人自己 / 后台面板 / 回放）。
    pub const fn judge() -> Self {
        Perspective {
            seat: None,
            role: None,
            is_judge: true,
        }
    }

    /// 监听面板里以「玩家视角」回放某座位（M5 用）。
    pub const fn panel_as(seat: Seat, role: Role) -> Self {
        Perspective::player(seat, role)
    }

    /// 是否为法官视角。
    pub const fn is_judge(&self) -> bool {
        self.is_judge
    }

    /// 所代表的座位（法官/公开视角为 `None`）。
    pub const fn seat(&self) -> Option<Seat> {
        self.seat
    }

    /// 所代表的角色（公开视角为 `None`）。仅供引擎与 AI 层取用，禁止直接送给 Bot 渲染。
    pub const fn role(&self) -> Option<Role> {
        self.role
    }

    /// 能否看到某可见范围内的信息。
    pub const fn can_see(&self, visibility: Visibility) -> bool {
        if self.is_judge {
            return true;
        }
        match visibility {
            Visibility::Public => true,
            Visibility::Judge => self.is_judge,
            Visibility::Seat(seat) => match self.seat {
                Some(mine) => mine == seat,
                None => false,
            },
            Visibility::Wolves => matches!(self.role, Some(Role::Wolf)),
        }
    }
}

/// 引擎产出的一条事件。`text` 是已经按「法官视角」渲染好的完整文案，
/// 分发给群里时再按 [`Visibility`] 做可见裁剪（`docs/PLAN.md` D8）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameEvent {
    /// 局内单调序号，从 1 开始（面板按它增量拉取）
    pub seq: u64,
    /// 可见范围
    pub visibility: Visibility,
    /// 事件类型（稳定字符串，面板与回放按它着色）
    pub kind: String,
    /// 法官视角文案
    pub text: String,
}

impl GameEvent {
    /// 构造事件。
    pub fn new(
        seq: u64,
        kind: impl Into<String>,
        visibility: Visibility,
        text: impl Into<String>,
    ) -> Self {
        GameEvent {
            seq,
            visibility,
            kind: kind.into(),
            text: text.into(),
        }
    }

    /// 按视角裁剪：不可见返回 `None`（调用方据此决定「不发」而不是「发空消息」）。
    pub fn render(&self, perspective: &Perspective) -> Option<&str> {
        if perspective.can_see(self.visibility) {
            Some(&self.text)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(v: Visibility) -> GameEvent {
        GameEvent::new(1, "test", v, "文本")
    }

    #[test]
    fn public_is_zero_leak() {
        let e = event(Visibility::Public);
        assert_eq!(e.render(&Perspective::public()), Some("文本"));
        assert_eq!(
            e.render(&Perspective::player(3, Role::Villager)),
            Some("文本")
        );
    }

    #[test]
    fn seat_info_only_that_seat() {
        let e = event(Visibility::Seat(3));
        assert!(e.render(&Perspective::public()).is_none());
        assert!(e.render(&Perspective::player(4, Role::Seer)).is_none());
        assert_eq!(e.render(&Perspective::player(3, Role::Seer)), Some("文本"));
        assert_eq!(
            e.render(&Perspective::judge()),
            Some("文本"),
            "法官永远可见"
        );
    }

    #[test]
    fn wolf_chat_not_leaked_to_good() {
        let e = event(Visibility::Wolves);
        assert!(e.render(&Perspective::public()).is_none());
        assert!(e.render(&Perspective::player(1, Role::Seer)).is_none());
        assert_eq!(e.render(&Perspective::player(5, Role::Wolf)), Some("文本"));
        assert_eq!(e.render(&Perspective::judge()), Some("文本"));
    }

    #[test]
    fn judge_only_invisible_to_players() {
        let e = event(Visibility::Judge);
        assert!(e.render(&Perspective::public()).is_none());
        assert!(e.render(&Perspective::player(1, Role::Wolf)).is_none());
        assert_eq!(e.render(&Perspective::judge()), Some("文本"));
    }
}
