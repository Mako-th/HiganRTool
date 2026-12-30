//! 検査に使う合成のリプレイ（`.rpy`）を組み立てる。
//! 書くのは入力の配列A・B・C、FPS表のD、ゲームが検査するヘッダだけ。名前は既定の`NO NAME`にし、実在の値は入れない。
//! 組み立てる側と読む側（`replay_decode`）が同じ思い違いをしていると往復の検査は通ってしまう。そのため読む側には仕様から手で組んだサンプルの検査もある。

use crate::replay::put_u32;
use crate::replay_decode::{
    BLOCKS_START, BODY_START, CHECKSUM_SEED, CHUNK_FRAMES, ENC_START, FPS_EVERY, SLOTS,
    STAGE_HEADER_LEN, encrypt_in_place, expected_fps_len, lzss_compress,
};

/// 1つの枠（ステージ）の中身。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSpec {
    /// 枠の番号（0〜9）。9 = Match
    pub slot: u8,
    pub rng_seed: u16,
    pub p1_character: u8,
    pub p2_character: u8,
    /// 0 = 人間、1 = CPU
    pub p1_human_cpu: u8,
    pub p2_human_cpu: u8,
    pub p2_cpu_level: u16,
    pub p1_inputs: Vec<u16>,
    pub p2_inputs: Vec<u16>,
    /// 配列C（1Pと2Pを合わせた入力）。`None`なら`A | B`。実際のリプレイもこの形。
    pub p3_inputs: Option<Vec<u16>>,
    /// 配列D（FPS表）。`None`ならフレーム数から決まる長さで全部60。
    pub fps: Option<Vec<u8>>,
}

impl StageSpec {
    pub fn new(slot: u8, p1_inputs: Vec<u16>, p2_inputs: Vec<u16>) -> Self {
        StageSpec {
            slot,
            rng_seed: 0xBEEF,
            p1_character: 3,
            p2_character: 11,
            p1_human_cpu: 0,
            p2_human_cpu: 0,
            p2_cpu_level: 15,
            p1_inputs,
            p2_inputs,
            p3_inputs: None,
            fps: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildSpec {
    /// 暗号の鍵（`+0x15`）。
    pub key: u8,
    /// `+0x14`の値。ゲームは意味のない乱数を入れる。
    pub junk: u8,
    /// 0 = Story、1 = Extra、2 = Match
    pub game_mode: u8,
    pub difficulty: u8,
    pub stages: Vec<StageSpec>,
    /// USERチャンクの本文（Shift-JIS。末尾のNULは足す）。
    pub user_text: Vec<u8>,
}

impl BuildSpec {
    /// Match（枠9だけ。2サイドとも人間）。
    pub fn match_replay(key: u8, p1_inputs: Vec<u16>, p2_inputs: Vec<u16>) -> Self {
        BuildSpec {
            key,
            junk: 0x5A,
            game_mode: 2,
            difficulty: 1,
            stages: vec![StageSpec::new(9, p1_inputs, p2_inputs)],
            user_text: b"HIGANR TEST\r\n".to_vec(),
        }
    }
}

/// 配列A・B・Cのブロック。先頭に0x20バイトの構造体があり、その後ろに1フレームにつきu16を1つ並べる。
fn stage_block(spec: &StageSpec, side: u8, words: &[u16]) -> Vec<u8> {
    let mut b = vec![0u8; STAGE_HEADER_LEN];
    if side < 2 {
        b[0x04..0x06].copy_from_slice(&spec.rng_seed.to_le_bytes());
        let (ch, hc) = if side == 0 {
            (spec.p1_character, spec.p1_human_cpu)
        } else {
            (spec.p2_character, spec.p2_human_cpu)
        };
        b[0x06] = ch;
        b[0x07] = hc;
        if side == 1 {
            b[0x0A..0x0C].copy_from_slice(&spec.p2_cpu_level.to_le_bytes());
        }
    } else {
        // Cは`+0x04`（RNG）以外0。
        b[0x04..0x06].copy_from_slice(&spec.rng_seed.to_le_bytes());
    }
    for w in words {
        b.extend_from_slice(&w.to_le_bytes());
    }
    b
}

/// 合成のリプレイを組み立てる。末尾にUSERチャンクを1つ付ける。`slot`（0〜9）が重ならないようにするのは呼び手の責任。
pub fn build_replay(spec: &BuildSpec) -> Vec<u8> {
    // 本体: `0xC0`以降。ヘッダ部（`0xC0`〜`0x1EC`）→ 配列A・B・C・Dの順に使う枠だけ。
    let mut body = vec![0u8; BLOCKS_START - BODY_START];
    body[0] = 0x77; // 0xC0: 乱数のゴミ
    body[1] = b'a'; // 0xC1: バージョンの枝番
    body[2..4].copy_from_slice(&0x0150u16.to_le_bytes()); // 0xC2
    body[0xC4 - BODY_START..0xC4 - BODY_START + 9].copy_from_slice(b"26/01/01\0"); // 日付（合成）
    body[0xCE - BODY_START..0xCE - BODY_START + 8].copy_from_slice(b"NO NAME\0"); // 既定の名前
    body[0xD7 - BODY_START] = spec.difficulty;
    for (i, x) in body[0xDC - BODY_START..0x1A8 - BODY_START]
        .iter_mut()
        .enumerate()
    {
        *x = (i % 251) as u8; // オプションのブロックの代わり
    }
    body[0x1DC - BODY_START..0x1DC - BODY_START + 6].copy_from_slice(b"0150a\0");
    body[0x1E4 - BODY_START] = spec.game_mode;

    let mut table = [[0u32; SLOTS]; 4];
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    let mut pos = BLOCKS_START;
    let mut place = |ai: usize, slot: usize, blk: Vec<u8>| {
        table[ai][slot] = pos as u32;
        pos += blk.len();
        blocks.push(blk);
    };
    for ai in 0..3usize {
        for st in &spec.stages {
            let words: Vec<u16> = match ai {
                0 => st.p1_inputs.clone(),
                1 => st.p2_inputs.clone(),
                _ => st.p3_inputs.clone().unwrap_or_else(|| {
                    st.p1_inputs
                        .iter()
                        .zip(&st.p2_inputs)
                        .map(|(a, b)| a | b)
                        .collect()
                }),
            };
            place(ai, st.slot as usize, stage_block(st, ai as u8, &words));
        }
    }
    for st in &spec.stages {
        let frames = st.p1_inputs.len();
        let fps = st
            .fps
            .clone()
            .unwrap_or_else(|| vec![60u8; expected_fps_len(frames)]);
        place(3, st.slot as usize, fps);
    }
    for b in &blocks {
        body.extend_from_slice(b);
    }

    let lzss = lzss_compress(&body);
    let comp_size = BODY_START + lzss.len();
    let mut plain = vec![0u8; BODY_START];
    plain[0..4].copy_from_slice(b"T9RP");
    plain[4] = 2;
    plain[7] = 1;
    put_u32(&mut plain, 0x0C, comp_size as u32);
    plain[0x14] = spec.junk;
    plain[0x15] = spec.key;
    put_u32(&mut plain, 0x18, lzss.len() as u32);
    put_u32(&mut plain, 0x1C, body.len() as u32);
    for (ai, base) in [0x20usize, 0x48, 0x70, 0x98].iter().enumerate() {
        for (slot, &ptr) in table[ai].iter().enumerate() {
            put_u32(&mut plain, base + 4 * slot, ptr);
        }
    }
    plain.extend_from_slice(&lzss);
    let sum = plain[0x15..comp_size]
        .iter()
        .fold(CHECKSUM_SEED, |s, &b| s.wrapping_add(u32::from(b)));
    put_u32(&mut plain, 0x10, sum);
    let mut file = plain;
    encrypt_in_place(&mut file[ENC_START..comp_size], spec.key);

    // USERチャンク。全長は本文 + 13 を偶数へ切り上げる（ゲームと同じ）。`+0x08`はゲームが初期化しない4バイト。
    let total = (spec.user_text.len() + 13 + 1) & !1;
    file.extend_from_slice(b"USER");
    file.extend_from_slice(&(total as u32).to_le_bytes());
    file.extend_from_slice(&0x7FFF_FF00u32.to_le_bytes());
    file.extend_from_slice(&spec.user_text);
    file.push(0);
    file.resize(comp_size + total, 0);
    file
}

/// 読む側の`CHUNK_FRAMES`と`FPS_EVERY`。検査が期待する値と比べる。
pub fn chunk_constants() -> (usize, usize) {
    (CHUNK_FRAMES, FPS_EVERY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::{MarkRead, read_mark};

    #[test]
    fn built_file_is_a_valid_container_for_replay_rs() {
        let f = build_replay(&BuildSpec::match_replay(0x60, vec![1, 2, 3], vec![0, 0, 4]));
        let layout = crate::replay::parse(&f).unwrap();
        assert_eq!(layout.chunks.len(), 1);
        assert_eq!(read_mark(&f).unwrap(), MarkRead::Absent);
        assert_eq!(chunk_constants(), (3598, 30));
    }
}
