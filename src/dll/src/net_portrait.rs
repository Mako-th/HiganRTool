//! キャラ選択でDLLがカーソルを書いたとき、立ち絵とサイドの目印（1P・2Pがどのキャラにいるかの印）を新しい位置に合わせる。
//! ゲームで立ち絵と目印が動くのはゲーム自身のカーソルの移動の処理だけ。DLLはカーソルの値を直に書くのでその処理が呼ぶ関数を代わりに呼ぶ。
//! DLLがカーソルを書くのは決定を入れるtickと、相手のサイドの位置を画面に出すとき。
//!
//! ここで決めるのは呼ぶかどうか・どの関数か・引数だけ。実際に呼ぶのは`net_game.rs`と`script_win.rs`。
//! ゲームのスレッドで走るので確保もパニックしうる添字も使わない（添字は`get`）。
#![forbid(unsafe_code)]

use higanr_core::menu_model::{CHARA_BY_CURSOR, SCREEN_CHARA};

use crate::net_select::{MenuView, accepting};
use crate::th09_addr::{
    CHARA_TABLE, PORTRAIT_BASE_A, PORTRAIT_BASE_B, PORTRAIT_COUNT, PORTRAIT_STRIDE,
};

/// 呼ぶゲームの関数。アドレスは`th09_addr::PORTRAIT_SITES`の同じ名前の行にある。
/// どれもthiscall（ecx = MainMenu）で引数は4つ、`ret 0x10`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortraitFn {
    /// 立ち絵を替えて滑らせる（`0x00424EDD`。ANMの割り込み8 / 7）。ゲームは1Pのカーソルが進んだときと2Pのカーソルが戻ったときに呼ぶ。
    Slide,
    /// `Slide`の逆向き（`0x00424FB0`。割り込み0xF / 0xE）。
    /// `plan`は呼ばない。表`PORTRAIT_SITES`の添字（1）と起動時の照合のために残す。
    #[allow(dead_code)] // 表の添字のためだけに残す（上の注）。
    SlideBack,
    /// サイドの目印を動かし、アイコンの色を替える（`0x00425233`）。
    Marker,
}

impl PortraitFn {
    pub fn index(self) -> usize {
        match self {
            PortraitFn::Slide => 0,
            PortraitFn::SlideBack => 1,
            PortraitFn::Marker => 2,
        }
    }
}

/// 関数1回の呼び出し。`args`はecxの後に渡す4つの引数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortraitCall {
    pub f: PortraitFn,
    pub args: [u32; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// 書いたカーソルが前と同じ。立ち絵は今のままでよい。
    Unchanged,
    /// 呼ばない。画面か状態が違う・MainMenuか部品がない・関数の先頭のバイト列が合わない・自分のPCで未解放・値が範囲外のどれか。
    Refused,
    /// この順に3つ呼ぶ。`m`はecxに渡すMainMenuのアドレス。
    Calls { m: u32, calls: [PortraitCall; 3] },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Followed {
    Called,
    Unchanged,
    Refused,
}

/// 自分のPCで未解放のキャラにカーソルを書いたときも呼ぶかどうか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locked {
    /// 呼ばない。決定を入れるtickにカーソルを合わせるとき。
    Refuse,
    /// 呼ぶ。相手のサイドの位置を画面に出すとき。相手のPCでは解放済みなのでこちらの画面にもそのキャラの立ち絵を出す。
    ///
    /// 未解放のキャラでの見え方（逆アセンブルからの見込み。実機の画面では検証していない）:
    /// - 立ち絵: 正しく出る。`0x00424EDD`は16本の部品を全部替え、解放のフラグを読まない
    /// - サイドの目印: 次の解放済みのマスに載る。`0x00425233`は解放済みのアイコンの数で位置を決める
    Allow,
}

/// `plan`が条件として見るゲームの状態。例外を出さない読み方で読み、確保しない。
pub trait PortraitEnv {
    /// キャラが自分のPCで解放済みかどうか（`[0x4A81CC + キャラ]`。ゲームは`0x0042306E`で読む）。
    /// 調べるのは書いた後のカーソルのキャラだけ。ゲームのカーソルは未解放のキャラを飛ばすので動く前の位置は解放済み。
    fn unlocked(&mut self, chara: u8) -> bool;
    /// MainMenuのアドレス（ecxに渡す）。
    /// MainMenuと部品の配列（`[M+0x11B98]`）が0でなく、起動時に関数の先頭のバイト列が合っていたときだけ`Some`。
    fn ready(&mut self) -> Option<u32>;
}

/// カーソルの位置（0〜15）にいるキャラの番号。ゲームの表`0x4A1E2C`と同じ並び。範囲外は`None`。
fn chara_of(cursor: u32) -> Option<u32> {
    CHARA_BY_CURSOR.get(cursor as usize).map(|&c| u32::from(c))
}

/// サイド`seat`（0 = 1P、1 = 2P）のカーソルを`new_cursor`に書いた直後に呼ぶ関数を決める。`v`は書く前に読んだ選択画面。
/// 順番はゲームのカーソルの移動と同じで立ち絵を2回呼んでからサイドの目印を呼ぶ。
/// 立ち絵の2回は部品の番号が違う（1Pは`0x5C`と`0x3C`、2Pは`0x5D`と`0x3D`）。
/// `env`を読むのはカーソルが変わっていて画面も合っているときだけ。
///
/// 立ち絵はカーソルの向きに関わらず`Slide`で呼ぶ。
/// ゲームは向きで`0x00424EDD`と`0x00424FB0`を使い分ける（1Pは`0x00428A90`〜`0x00428AA5`、2Pは`0x00428C05`〜`0x00428C23`）。
/// しかし決定のtickに`0x00424FB0`を呼ぶと立ち絵が替わらず、マップの画面まで前のキャラが残る。
/// `0x00424FB0`は中でANMのVMを回さない。替わらないのはそのためと見ている（推定）。
pub fn plan(
    v: &MenuView,
    seat: usize,
    new_cursor: u32,
    locked: Locked,
    env: &mut impl PortraitEnv,
) -> Plan {
    let other = match seat {
        0 => 1,
        1 => 0,
        _ => return Plan::Refused,
    };
    let (Some(&old), Some(&other_cursor)) = (v.chara_cursor.get(seat), v.chara_cursor.get(other))
    else {
        return Plan::Refused;
    };
    let (Some(own), Some(other_ch), Some(_)) =
        (chara_of(new_cursor), chara_of(other_cursor), chara_of(old))
    else {
        return Plan::Refused;
    };
    if old == new_cursor {
        return Plan::Unchanged;
    }
    // 押下を受け付けている状態のキャラ選択だけ。ほかの画面にはキャラ選択の部品がない。
    if !accepting(v) || v.screen != u32::from(SCREEN_CHARA) {
        return Plan::Refused;
    }
    let Ok(own_byte) = u8::try_from(own) else {
        return Plan::Refused;
    };
    if locked == Locked::Refuse && !env.unlocked(own_byte) {
        return Plan::Refused;
    }
    let Some(m) = env.ready() else {
        return Plan::Refused;
    };
    let s = seat as u32;
    let slide = PortraitFn::Slide;
    let part = |f: PortraitFn, base: u32| PortraitCall {
        f,
        args: [own, base + s, PORTRAIT_COUNT, PORTRAIT_STRIDE],
    };
    Plan::Calls {
        m,
        calls: [
            part(slide, PORTRAIT_BASE_A),
            part(slide, PORTRAIT_BASE_B),
            PortraitCall {
                f: PortraitFn::Marker,
                args: [s, own, other_ch, CHARA_TABLE],
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> MenuView {
        MenuView {
            screen: 8,
            sub: 1,
            trans: 0,
            cursor: 0,
            chara_cursor: [5, 9],
            decided: [0, 0],
            select_kind: 0,
            map_list: [0xFF; 16],
        }
    }

    const M: u32 = 0x0123_4560;

    struct Fake {
        m: Option<u32>,
        unlocked: bool,
        asked_unlocked: Vec<u8>,
        asked_ready: u32,
    }

    impl Fake {
        fn open() -> Self {
            Fake {
                m: Some(M),
                unlocked: true,
                asked_unlocked: Vec::new(),
                asked_ready: 0,
            }
        }
    }

    impl PortraitEnv for Fake {
        fn unlocked(&mut self, chara: u8) -> bool {
            self.asked_unlocked.push(chara);
            self.unlocked
        }
        fn ready(&mut self) -> Option<u32> {
            self.asked_ready += 1;
            self.m
        }
    }

    fn go(v: &MenuView, seat: usize, new: u32) -> Plan {
        plan(v, seat, new, Locked::Refuse, &mut Fake::open())
    }

    fn calls(p: Plan) -> [PortraitCall; 3] {
        match p {
            Plan::Calls { m, calls } => {
                assert_eq!(m, M, "ecx は MainMenu");
                calls
            }
            other => panic!("呼ぶはずが {other:?}"),
        }
    }

    fn call(f: PortraitFn, a: [u32; 4]) -> PortraitCall {
        PortraitCall { f, args: a }
    }

    #[test]
    fn the_site_table_matches_the_call_order() {
        use crate::sites::check_table;
        use crate::th09_addr::{
            FORBIDDEN, PORTRAIT_MARKER_SITE, PORTRAIT_SITES, PORTRAIT_SLIDE_BACK_SITE,
            PORTRAIT_SLIDE_SITE, SITES,
        };
        for (f, name, addr) in [
            (PortraitFn::Slide, PORTRAIT_SLIDE_SITE, 0x0042_4EDD),
            (PortraitFn::SlideBack, PORTRAIT_SLIDE_BACK_SITE, 0x0042_4FB0),
            (PortraitFn::Marker, PORTRAIT_MARKER_SITE, 0x0042_5233),
        ] {
            let d = &PORTRAIT_SITES[f.index()];
            assert_eq!((d.name, d.addr), (name, addr), "{f:?}");
            assert!(d.expected.len() >= 26, "{name}: 署名が短い");
            assert_eq!(d.expected[0], 0x55, "{name}: 入口は push ebp");
        }
        assert_eq!(PORTRAIT_SITES.len(), 3);
        assert_ne!(
            PORTRAIT_SITES[0].expected, PORTRAIT_SITES[1].expected,
            "スライドの 2 本は署名で区別する"
        );
        assert_eq!(check_table(PORTRAIT_SITES, FORBIDDEN), Ok(()));
        let mut both = SITES.to_vec();
        both.extend_from_slice(PORTRAIT_SITES);
        assert_eq!(check_table(&both, FORBIDDEN), Ok(()), "SITES と重ならない");
    }

    #[test]
    fn player1_forward_calls_slide_then_marker() {
        let c = calls(go(&view(), 0, 6));
        assert_eq!(
            c,
            [
                call(PortraitFn::Slide, [6, 0x5C, 16, 2]),
                call(PortraitFn::Slide, [6, 0x3C, 16, 2]),
                call(PortraitFn::Marker, [0, 6, 7, CHARA_TABLE]),
            ]
        );
        let mut v = view();
        v.chara_cursor[0] = 6;
        let c = calls(go(&v, 0, 7));
        assert_eq!(c[0].args[0], 0x0E);
        assert_eq!(c[2].args[1], 0x0E);
    }

    #[test]
    fn every_direction_uses_slide_for_both_seats() {
        for seat in [0usize, 1] {
            for old in 0..16u32 {
                for new in 0..16u32 {
                    if old == new {
                        continue;
                    }
                    let mut v = view();
                    v.chara_cursor[seat] = old;
                    let c = calls(go(&v, seat, new));
                    assert_eq!(
                        [c[0].f, c[1].f, c[2].f],
                        [PortraitFn::Slide, PortraitFn::Slide, PortraitFn::Marker],
                        "席 {seat}: {old} → {new}"
                    );
                }
            }
        }
    }

    #[test]
    fn player2_is_mirrored() {
        let c = calls(go(&view(), 1, 8));
        assert_eq!(
            c,
            [
                call(PortraitFn::Slide, [15, 0x5D, 16, 2]),
                call(PortraitFn::Slide, [15, 0x3D, 16, 2]),
                call(PortraitFn::Marker, [1, 15, 5, CHARA_TABLE]),
            ]
        );
        let c = calls(go(&view(), 1, 10));
        assert_eq!(
            c[0],
            call(PortraitFn::Slide, [8, 0x5D, 16, 2]),
            "表の [10] = 8"
        );
    }

    #[test]
    fn unchanged_cursor_calls_nothing_and_reads_nothing() {
        let mut env = Fake::open();
        for seat in [0usize, 1] {
            let same = view().chara_cursor[seat];
            assert_eq!(
                plan(&view(), seat, same, Locked::Refuse, &mut env),
                Plan::Unchanged
            );
        }
        assert_eq!((env.asked_ready, env.asked_unlocked.len()), (0, 0));
    }

    #[test]
    fn every_closed_gate_refuses() {
        let v = view();
        for bad in [
            MenuView { screen: 7, ..v },
            MenuView { screen: 16, ..v },
            MenuView { sub: 0, ..v },
            MenuView { trans: 1, ..v },
            MenuView {
                select_kind: 1,
                ..v
            },
        ] {
            assert_eq!(go(&bad, 0, 6), Plan::Refused, "{bad:?}");
        }
        let mut no_m = Fake::open();
        no_m.m = None;
        assert_eq!(
            plan(&v, 0, 6, Locked::Refuse, &mut no_m),
            Plan::Refused,
            "M か署名"
        );
        let mut locked = Fake::open();
        locked.unlocked = false;
        assert_eq!(
            plan(&v, 0, 7, Locked::Refuse, &mut locked),
            Plan::Refused,
            "未解放"
        );
        assert_eq!(
            locked.asked_unlocked,
            vec![0x0E],
            "書いたカーソル 7 の表のキャラ"
        );
        assert_eq!(locked.asked_ready, 0, "未解放なら MainMenu を読まない");
        assert_eq!(go(&v, 0, 16), Plan::Refused, "カーソルが範囲の外");
        assert_eq!(go(&v, 2, 6), Plan::Refused, "席が範囲の外");
        let mut w = v;
        w.chara_cursor[0] = 16;
        assert_eq!(go(&w, 0, 6), Plan::Refused, "前のカーソルが範囲の外");
        let mut w = v;
        w.chara_cursor[1] = 99;
        assert_eq!(go(&w, 0, 6), Plan::Refused, "相手のカーソルが範囲の外");
    }

    #[test]
    fn the_peer_position_path_calls_even_for_a_locally_locked_chara() {
        let v = view();
        let mut locked = Fake::open();
        locked.unlocked = false;
        let c = calls(plan(&v, 1, 7, Locked::Allow, &mut locked));
        assert_eq!(c[0], call(PortraitFn::Slide, [0x0E, 0x5D, 16, 2]));
        assert!(locked.asked_unlocked.is_empty(), "解放の印を読まない");
        for bad in [
            MenuView { screen: 16, ..v },
            MenuView { sub: 0, ..v },
            MenuView { trans: 1, ..v },
        ] {
            let mut env = Fake::open();
            env.unlocked = false;
            assert_eq!(
                plan(&bad, 1, 7, Locked::Allow, &mut env),
                Plan::Refused,
                "{bad:?}"
            );
        }
        let mut no_m = Fake::open();
        no_m.m = None;
        assert_eq!(
            plan(&v, 1, 7, Locked::Allow, &mut no_m),
            Plan::Refused,
            "M か署名"
        );
        assert_eq!(
            plan(&v, 1, 9, Locked::Allow, &mut Fake::open()),
            Plan::Unchanged
        );
    }
}
