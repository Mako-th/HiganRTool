//! リリカの9面の会話に出るメルランとルナサの立ち絵を2Pカラーにする。
//!
//! 会話用の`pl06_fc_s.anm`には1Pカラーの絵しか入っていない。
//! 同じ絵の2Pカラー版はこの2人を対戦で使うときの`pl14b.anm`（メルラン）と`pl15b.anm`（ルナサ）に入っている。
//! 表情の名前（`no`・`an`・`dp`・`pr`と下半分の`_b`）で対応を取り、画素だけをコピーする。会話が指定する番号と表情の対応は変わらない。
#![forbid(unsafe_code)]

use std::ops::Range;

/// ANMのヘッダの大きさ。画像1枚に1つあり、次のヘッダへのオフセットで順につながる。
pub const HEADER_LEN: usize = 0x40;
/// ヘッダの中の位置: 画像の名前・画素が入った`THTX`ブロック・次のヘッダへのオフセット。どれもヘッダの先頭から数える。次のヘッダへのオフセットは最後の画像では0。
const NAME_AT: usize = 0x1C;
pub const THTX_AT: usize = 0x30;
pub const NEXT_AT: usize = 0x38;
/// `THTX`のブロックの先頭: 目印4バイト・未使用2・形式2・幅2・高さ2・画素のバイト数4。この後に画素が続く。
pub const THTX_LEN: usize = 16;
pub const THTX_SIZE_AT: usize = 12;
/// 1ファイルで読む画像数の上限。壊れたオフセットで回り続けないため。花映塚のファイルは多くて24枚。
pub const MAX_IMAGES: usize = 64;

/// 画像の名前の先頭部分。会話用のファイルでの名前と、対応する2Pカラーのファイルでの名前。
const MERLIN: (&str, &str) = ("pl06s_fc2_", "pl14b_fc_");
const LUNASA: (&str, &str) = ("pl06s_fc3_", "pl15b_fc_");

struct Image {
    /// フォルダを除いた名前。
    name: String,
    /// 形式・幅・高さ・画素のバイト数。
    shape: [u8; THTX_LEN - 6],
    pixels: Range<usize>,
}

fn u32_at(b: &[u8], at: usize) -> Option<usize> {
    let w = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(w.try_into().ok()?) as usize)
}

/// ファイルの中の画像を並びの順に返す。範囲の外を指すオフセットがあれば`None`。
fn images(b: &[u8]) -> Option<Vec<Image>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    for _ in 0..MAX_IMAGES {
        let entry = b.get(at..)?;
        let name = entry.get(u32_at(entry, NAME_AT)?..)?;
        let name = &name[..name.iter().position(|&c| c == 0)?];
        let name = core::str::from_utf8(name).ok()?;
        let thtx = at.checked_add(u32_at(entry, THTX_AT)?)?;
        let head = b.get(thtx..thtx.checked_add(THTX_LEN)?)?;
        if &head[..4] != b"THTX" {
            return None;
        }
        let start = thtx + THTX_LEN;
        let pixels = start..start.checked_add(u32_at(head, THTX_SIZE_AT)?)?;
        b.get(pixels.clone())?;
        out.push(Image {
            name: name.rsplit('/').next().unwrap_or(name).to_string(),
            shape: head[6..].try_into().ok()?,
            pixels,
        });
        match u32_at(entry, NEXT_AT)? {
            0 => return Some(out),
            next => at = at.checked_add(next)?,
        }
    }
    None
}

/// `story`（`pl06_fc_s.anm`の中身）の画素を2Pカラーに替える。
/// `merlin`・`lunasa`: `pl14b.anm`と`pl15b.anm`の中身
/// 全部の絵に同じ大きさと形式の相手があるときだけ書く。1枚でもなければ何も書かずに理由を返す。
/// 戻り値: 替えた枚数
pub fn recolor(story: &mut [u8], merlin: &[u8], lunasa: &[u8]) -> Result<usize, String> {
    let read = |b: &[u8], what: &str| images(b).ok_or(format!("{what} の構造が想定外"));
    let faces = read(story, "pl06_fc_s.anm")?;
    let sisters = [
        (MERLIN, merlin, read(merlin, "pl14b.anm")?),
        (LUNASA, lunasa, read(lunasa, "pl15b.anm")?),
    ];
    let mut plan = Vec::new();
    for f in &faces {
        let (src, from) = sisters
            .iter()
            .find_map(|((head, head_2p), src, images)| {
                let want = format!("{head_2p}{}", f.name.strip_prefix(head)?);
                let i = images
                    .iter()
                    .find(|i| i.name == want && i.shape == f.shape)?;
                Some((*src, i.pixels.clone()))
            })
            .ok_or_else(|| format!("{} に対応する2Pカラーの絵がない", f.name))?;
        plan.push((f.pixels.clone(), &src[from]));
    }
    for (to, px) in &plan {
        story[to.clone()].copy_from_slice(px);
    }
    Ok(plan.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 画像を並べた合成のANM。（名前, 幅, 画素の値）。高さは2、1画素4バイト。
    fn anm(list: &[(&str, u16, u8)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, (name, w, v)) in list.iter().enumerate() {
            let path = format!("data/pl/{name}.png\0");
            let thtx = HEADER_LEN + path.len();
            let size = usize::from(*w) * 2 * 4;
            let mut e = vec![0u8; HEADER_LEN];
            let mut put = |at: usize, v: usize| {
                e[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
            };
            put(NAME_AT, HEADER_LEN);
            put(THTX_AT, thtx);
            if i + 1 < list.len() {
                put(NEXT_AT, thtx + THTX_LEN + size);
            }
            e.extend(path.as_bytes());
            e.extend(b"THTX\0\0\x01\0");
            e.extend(w.to_le_bytes());
            e.extend(2u16.to_le_bytes());
            e.extend((size as u32).to_le_bytes());
            e.extend(vec![*v; size]);
            out.extend(e);
        }
        out
    }

    const STORY: [(&str, u16, u8); 4] = [
        ("pl06s_fc2_no", 8, 1),
        ("pl06s_fc3_no", 8, 2),
        ("pl06s_fc3_pr", 8, 3),
        ("pl06s_fc2_no_b", 4, 4),
    ];

    /// 会話用とは並びも枚数も違う対戦用のファイル。
    fn battle() -> (Vec<u8>, Vec<u8>) {
        let merlin = anm(&[
            ("pl14b", 8, 90),
            ("pl14b_fc_hp", 8, 91),
            ("pl14b_fc_no_b", 4, 14),
            ("pl14b_fc_no", 8, 11),
        ]);
        let lunasa = anm(&[("pl15b_fc_pr", 8, 13), ("pl15b_fc_no", 8, 12)]);
        (merlin, lunasa)
    }

    #[test]
    fn every_face_gets_the_pixels_of_the_same_expression_and_nothing_else_changes() {
        let (merlin, lunasa) = battle();
        let mut story = anm(&STORY);
        assert_eq!(recolor(&mut story, &merlin, &lunasa), Ok(4));
        // 画素の値だけを替えた合成のファイルと全部のバイトが同じ。
        let want = STORY.map(|(n, w, v)| (n, w, v + 10));
        assert_eq!(story, anm(&want));
    }

    #[test]
    fn one_missing_or_different_sized_face_leaves_the_whole_file_untouched() {
        let (merlin, lunasa) = battle();
        let no_pr = anm(&[("pl15b_fc_no", 8, 12)]);
        let small = anm(&[("pl15b_fc_pr", 4, 13), ("pl15b_fc_no", 8, 12)]);
        // メルランとルナサのファイルを取り違えたときも断る。
        for (m, l) in [(&merlin, &no_pr), (&merlin, &small), (&lunasa, &merlin)] {
            let mut story = anm(&STORY);
            assert!(recolor(&mut story, m, l).is_err());
            assert_eq!(story, anm(&STORY));
        }
    }

    #[test]
    fn broken_files_are_refused_without_a_panic() {
        let (merlin, lunasa) = battle();
        let whole = anm(&STORY);
        for cut in 0..whole.len() {
            let mut story = whole[..cut].to_vec();
            assert!(recolor(&mut story, &merlin, &lunasa).is_err(), "長さ {cut}");
        }
        // 1ワードずつ大きな値に壊す。
        for at in 0..HEADER_LEN + 40 {
            let mut story = whole.clone();
            story[at..at + 4].fill(0xFF);
            let _ = recolor(&mut story, &merlin, &lunasa);
            let mut m = merlin.clone();
            m[at..at + 4].fill(0xFF);
            let _ = recolor(&mut whole.clone(), &m, &lunasa);
        }
        // 自分の後ろへ戻る輪。
        let mut story = whole.clone();
        let next = u32_at(&story, NEXT_AT).unwrap();
        story[next + NEXT_AT..next + NEXT_AT + 4]
            .copy_from_slice(&(next as u32).wrapping_neg().to_le_bytes());
        assert!(recolor(&mut story, &merlin, &lunasa).is_err());
    }
}
