//! 内置板子不变量：人数 = 角色数、且全部通过 `validate`。

use werewolf_core::board::{builtin, validate};

#[test]
fn builtin_boards_validate_and_fill_seats() {
    let boards = builtin();
    assert!(boards.len() >= 4, "至少应有 6/9/12/12守卫 四套");
    for b in boards {
        assert_eq!(b.seats() as usize, b.roles.len(), "{}", b.id);
        validate(&b.roles, b.win).unwrap_or_else(|e| panic!("{}: {e}", b.id));
    }
}
