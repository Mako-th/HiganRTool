//! マッチ終了時のメニューの効果音の番号の検査。

use super::*;
use higanr_core::end_pick::Se;

/// 番号はゲーム自身の呼び出しの`push`の値。カーソル`0x0043570E push $0x0`・決定`0x0043575B push $0xa`・取り消し`0x00428F6D push $0xb`。
#[test]
fn each_end_menu_sound_maps_to_the_games_own_se_id() {
    assert_eq!(end_menu_se(Se::Cursor), (0x00, 0));
    assert_eq!(end_menu_se(Se::Decide), (0x0A, 0));
    assert_eq!(end_menu_se(Se::Cancel), (0x0B, 0));
}
