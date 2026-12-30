//! 文字の入力欄（ルーム名・プレイヤー名・LANのアドレス）のコピー（Ctrl+C）と貼り付け（Ctrl+V）。
//!
//! クリップボードはほかのアプリが開いていると待たされる。ゲームを止めないよう依頼ごとに短命のスレッドを作って読み書きする。
//! ゲームのスレッドがするのはスレッドを作ること（`ask`）と結果を読むこと（`take`）だけ。
//! 貼り付けで欄に入れる文字と画面に出す知らせは`higanr_core::net_menu`が決める。
//! 欄とクリップボードの中身は本ログに書かない。
#![forbid(unsafe_code)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;

use higanr_core::net_menu::{CLIP_WORDS, ClipAsk, ClipDone, ClipJob};

use crate::clipboard::Clipboard;
use crate::seq_box::{Read, SeqBox, load_words, store_words};

type Opened = Result<Box<dyn Clipboard>, String>;

/// 結果のバッファのワード数。先頭の1ワードは依頼の番号。
const WORDS: usize = 1 + CLIP_WORDS;

struct FieldClip {
    /// 最後の依頼の番号。前の依頼のスレッドが遅れて終わっても新しい結果を上書きさせない。
    latest: AtomicU32,
    done: SeqBox<WORDS>,
}

static FIELD: FieldClip = FieldClip::new();

/// コピーか貼り付けを別のスレッドに依頼する。ゲームのスレッドから呼ぶ。`open`は作ったスレッドで呼ばれる。
/// 戻り値: スレッドを作れたかどうか
pub fn ask(a: ClipAsk, open: impl FnOnce() -> Opened + Send + 'static) -> bool {
    FIELD.ask(a, open).is_some()
}

/// 依頼`id`の結果。まだなら`None`。ゲームのスレッドから呼んでよい。
pub fn take(id: u32) -> Option<ClipDone> {
    FIELD.take(id)
}

impl FieldClip {
    const fn new() -> FieldClip {
        FieldClip {
            latest: AtomicU32::new(0),
            done: SeqBox::new(),
        }
    }

    fn ask(
        &'static self,
        a: ClipAsk,
        open: impl FnOnce() -> Opened + Send + 'static,
    ) -> Option<JoinHandle<()>> {
        self.latest.store(a.id, Ordering::Release);
        std::thread::Builder::new()
            .name("higanr-field".into())
            .spawn(move || self.work(a, open))
            .map_err(|e| {
                crate::main_log::push(format!("入力欄: クリップボードの処理の開始不能（{e}）。"));
            })
            .ok()
    }

    /// 作ったスレッドの中身。パニックしても失敗の結果を書く。書かないとメニューが時間切れまで結果を待つ。
    fn work(&self, a: ClipAsk, open: impl FnOnce() -> Opened) {
        let done =
            catch_unwind(AssertUnwindSafe(|| run(a.job, open))).unwrap_or_else(|_| a.job.failed());
        self.post(a.id, done);
    }

    fn post(&self, id: u32, done: ClipDone) {
        let mut w = [0; WORDS];
        w[0] = id;
        w[1..].copy_from_slice(&done.to_words());
        self.done.write_if(
            || self.latest.load(Ordering::Acquire) == id,
            |d| store_words(d, &w),
        );
    }

    fn take(&self, id: u32) -> Option<ClipDone> {
        let Read::New(_, w) = self.done.read_with(0, load_words) else {
            return None;
        };
        let (&got, rest) = w.split_first()?;
        if got != id {
            return None;
        }
        ClipDone::from_words(rest.try_into().ok()?)
    }
}

fn run(job: ClipJob, open: impl FnOnce() -> Opened) -> ClipDone {
    let done = open().and_then(|mut clip| match job {
        ClipJob::Copy(text) => clip.write(text.as_str()).map(|()| ClipDone::Copied),
        ClipJob::Paste(field) => Ok(clip
            .read()?
            .map_or(ClipDone::Nothing, |text| field.pasted(&text))),
    });
    done.unwrap_or_else(|e| {
        let what = match job {
            ClipJob::Copy(_) => "クリップボードへのコピー不能",
            ClipJob::Paste(_) => "クリップボード読み込み不能",
        };
        crate::main_log::push(format!("入力欄: {what}（{e}）。"));
        job.failed()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::fake::FakeClipboard;
    use higanr_core::net_menu::{ClipField, ClipText};
    use higanr_core::room_input::RoomBuf;

    type Open = fn() -> Opened;

    fn field_clip() -> &'static FieldClip {
        Box::leak(Box::new(FieldClip::new()))
    }

    fn paste(id: u32) -> ClipAsk {
        ClipAsk {
            id,
            job: ClipJob::Paste(ClipField::Room),
        }
    }

    fn room(s: &str) -> ClipText {
        ClipText::Room(RoomBuf::from_name(s).unwrap())
    }

    /// 頼んで、スレッドが終わってから結果を読む。
    fn finish(f: &'static FieldClip, a: ClipAsk, clip: &FakeClipboard) -> Option<ClipDone> {
        let clip = clip.clone();
        f.ask(a, move || Ok(Box::new(clip)))
            .unwrap()
            .join()
            .unwrap();
        f.take(a.id)
    }

    fn text_of(d: Option<ClipDone>) -> String {
        match d {
            Some(ClipDone::Pasted(t, _)) => t.as_str().to_string(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_paste_reads_the_clipboard_and_a_copy_writes_the_whole_field() {
        let (f, clip) = (field_clip(), FakeClipboard::default());
        assert_eq!(f.take(0), None, "頼む前から結果がある");
        assert_eq!(finish(f, paste(1), &clip), Some(ClipDone::Nothing), "空");
        clip.set(" my-room\r\nsecond");
        assert_eq!(text_of(finish(f, paste(2), &clip)), "my-room");
        assert_eq!(f.take(1), None, "前の番号に新しい結果を渡した");
        assert!(clip.writes().is_empty(), "貼り付けが書いた");
        let copy = ClipAsk {
            id: 3,
            job: ClipJob::Copy(room("a b.c")),
        };
        let reads = clip.0.lock().unwrap().reads;
        assert_eq!(finish(f, copy, &clip), Some(ClipDone::Copied));
        assert_eq!(clip.writes(), ["a b.c"]);
        assert_eq!(clip.0.lock().unwrap().reads, reads, "コピーが読んだ");
    }

    #[test]
    fn every_failure_still_gives_a_result() {
        let (f, clip) = (field_clip(), FakeClipboard::default());
        clip.set("abc");
        {
            let mut g = clip.0.lock().unwrap();
            (g.fail_read, g.fail_write) = (true, true);
        }
        let copy = |id| ClipAsk {
            id,
            job: ClipJob::Copy(room("abc")),
        };
        assert_eq!(finish(f, paste(1), &clip), Some(ClipDone::ReadFailed));
        assert_eq!(finish(f, copy(2), &clip), Some(ClipDone::CopyFailed));
        let opened: [(ClipAsk, Open, ClipDone); 3] = [
            (paste(3), || Err("開けない".into()), ClipDone::ReadFailed),
            (paste(4), || panic!("検査のパニック"), ClipDone::ReadFailed),
            (copy(5), || panic!("検査のパニック"), ClipDone::CopyFailed),
        ];
        for (a, open, want) in opened {
            f.ask(a, open).unwrap().join().unwrap();
            assert_eq!(f.take(a.id), Some(want), "{a:?}");
        }
    }

    #[test]
    fn a_late_older_job_does_not_replace_the_newer_result() {
        let f = field_clip();
        let (new, old) = (FakeClipboard::default(), FakeClipboard::default());
        new.set("newer");
        old.set("older");
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let slow = f
            .ask(paste(1), move || {
                let _ = wait.recv();
                Ok(Box::new(old))
            })
            .unwrap();
        assert_eq!(text_of(finish(f, paste(2), &new)), "newer");
        go.send(()).unwrap();
        slow.join().unwrap();
        assert_eq!(text_of(f.take(2)), "newer");
        assert_eq!(f.take(1), None);
    }
}
