//! 垂直同期の設定を聞くcallの表（`VSYNC_ANSWER_SITES`）と、メインループがデバイスの状態を聞く所の表（`LOST_SLEEP_SITES`）の検査（花映塚は使わない）。
use super::*;

fn instr_lens_cover_the_row(s: &SiteDef) {
    let lens = match s.kind {
        Use::VerifyOnly {
            instr_lens: Some(l),
        } => l,
        _ => panic!("{}: 境目つきの照合だけの行のはず", s.name),
    };
    assert_eq!(
        lens.iter().map(|&n| usize::from(n)).sum::<usize>(),
        s.expected.len(),
        "{}",
        s.name
    );
}

#[test]
fn rows_match_the_constants() {
    for s in VSYNC_ANSWER_SITES.iter().chain(LOST_SLEEP_SITES) {
        instr_lens_cover_the_row(s);
    }
    for (s, at) in VSYNC_ANSWER_SITES.iter().zip(VSYNC_ANSWER_CALL_AT) {
        let off = (at - s.addr) as usize;
        let call: [u8; 5] = s.expected[off..off + 5].try_into().unwrap();
        assert_eq!(call[0], 0xE8, "{}", s.name);
        assert_eq!(
            higanr_core::patch::call_target(at, &call),
            Some(VSYNC_FLAG_FN),
            "{}",
            s.name
        );
    }
    assert_eq!(VSYNC_OFF_WORD, SUPERVISOR + 0x450);
    let t = LOST_SLEEP_SITES[0].expected;
    assert_eq!(
        u32::from_le_bytes([t[1], t[2], t[3], t[4]]),
        D3D8_DEVICE_PTR
    );
    assert_eq!(&t[8..10], &[0xFF, 0x51]);
    assert_eq!(u32::from(t[10]), D3D8_TESTCOOP_SLOT);
    assert_eq!(D3D8_PRESENT_PARAMS + PP_PRESENT_INTERVAL, 0x004B_3480);
    // 設置のときに読めるかを調べるのは`OPTION_WINDOWED`の1バイトだけ。PresentationIntervalはそのまま読む（`pacing_win::RealClock::screen`）ので、2つが同じページにあることが要る。
    assert_eq!(
        OPTION_WINDOWED / 4096,
        (D3D8_PRESENT_PARAMS + PP_PRESENT_INTERVAL) / 4096
    );
    assert_eq!((D3D8_PRESENT_PARAMS + PP_PRESENT_INTERVAL) % 4, 0);
}
