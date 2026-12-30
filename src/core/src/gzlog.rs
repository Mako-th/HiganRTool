//! 大きいCSVのログ（`_net_frames.csv`・`_pacing.csv`・`_watch_frames.csv`）をgzipで書く・読む。
//! 圧縮は読み取りのスレッド（`_net_frames.csv`）と書き出しのスレッド（`_pacing.csv`）で走る。ゲームのスレッドはリングバッファへ書くだけ。
//!
//! ゲームを閉じるとプロセスごと消えて`Drop`も走らない。いつ止まっても読めるファイルにするために次の3つをする。
//! 1. `flush`は`SYNC_INTERVAL`ごとに1回だけsync flushにする。圧縮の途中のデータを書き出してバイトの境にそろえる処理。毎回すると圧縮率が落ちる
//! 2. sync flushのたびに仮の終わりの印を書き、書く位置を印の前へ戻す。次の書き込みが印を上書きする。ファイルはいつも最後のsync flushまでの完全なgzipになる（`Seek`できる書き先だけ）
//! 3. 読む側の`decode_lenient`は終わりの印がなくても読めた分を返す（`LogText::cut`がtrueになる）
//!
//! 失うのは最後のsync flushより後の約1秒分（60 fpsで約60行）。間隔を延ばせばファイルは少し小さくなるが失う行が増える。

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};

/// 圧縮の強さ。gzip -6と同じ。
const LEVEL: u32 = 6;

/// sync flushの間隔。`flush`は1秒ごとに呼ばれるので1秒より少し短くする。
/// ちょうど1秒だと1 ms早く呼ばれた回を飛ばして最大2秒分を失う。
pub const SYNC_INTERVAL: Duration = Duration::from_millis(900);

/// gzipのヘッダー（RFC 1952。mtime 0・XFL 0・OS不明）。
const HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
/// 空の最終ブロック（固定ハフマンの終端だけ）。sync flushでバイトの境にそろった直後に書くとdeflateがここで終わる。
const FINAL_BLOCK: [u8; 2] = [0x03, 0x00];
/// 仮の終わりの印の長さ（最終ブロック2 B・CRC32 4 B・元の長さ4 B）。
/// `finish`が書く本物の終わりは最短でもこの長さなので仮の印を必ず上書きする。
const TAIL_LEN: usize = 10;

/// 書き先の位置を`n`バイト戻す（`Seek`できる書き先だけが持つ）。
type Rewind<W> = fn(&mut W, usize) -> io::Result<()>;

fn rewind_seek<W: Seek>(w: &mut W, n: usize) -> io::Result<()> {
    w.seek(SeekFrom::Current(-(n as i64))).map(|_| ())
}

/// gzipで書くライター。`Drop`のときにも終わりの印を書く。
pub struct GzLogWriter<W: Write> {
    /// 閉じた後は`None`。
    enc: Option<DeflateEncoder<W>>,
    crc: Crc,
    header_done: bool,
    /// 前のsync flushの後に書き込みがあったかどうか。なければ`flush`は何も書かない。待っている間にファイルが伸びないようにする。
    dirty: bool,
    /// 最後にsync flushした時刻。まだなら`None`。最初の`flush`は間隔を待たずにsync flushする。すぐ終わった実行のログも読めるようにするため。
    last_sync: Option<Instant>,
    sync_interval: Duration,
    rewind: Option<Rewind<W>>,
}

impl<W: Write> GzLogWriter<W> {
    pub fn new(inner: W) -> Self {
        Self::with_sync_interval(inner, SYNC_INTERVAL)
    }

    /// 検査用に間隔を変えられる。`Duration::ZERO`なら`flush`のたびにsync flushする。
    pub fn with_sync_interval(inner: W, sync_interval: Duration) -> Self {
        GzLogWriter {
            enc: Some(DeflateEncoder::new(inner, Compression::new(LEVEL))),
            crc: Crc::new(),
            header_done: false,
            dirty: false,
            last_sync: None,
            sync_interval,
            rewind: None,
        }
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.close()
    }

    fn enc(&mut self) -> io::Result<&mut DeflateEncoder<W>> {
        self.enc
            .as_mut()
            .ok_or_else(|| io::Error::other("gzip は閉じ済み"))
    }

    fn ensure_header(&mut self) -> io::Result<()> {
        if !self.header_done {
            self.enc()?.get_mut().write_all(&HEADER)?;
            self.header_done = true;
        }
        Ok(())
    }

    fn trailer(&self) -> [u8; 8] {
        let mut t = [0u8; 8];
        t[..4].copy_from_slice(&self.crc.sum().to_le_bytes());
        t[4..].copy_from_slice(&self.crc.amount().to_le_bytes());
        t
    }

    /// 終わりの印まで書いて書き先を返す。
    fn close(&mut self) -> io::Result<W> {
        self.ensure_header()?;
        let enc = self
            .enc
            .take()
            .ok_or_else(|| io::Error::other("gzip は閉じ済み"))?;
        let mut w = enc.finish()?;
        w.write_all(&self.trailer())?;
        Ok(w)
    }

    /// sync flushする。`Seek`できる書き先なら仮の終わりの印を書いて位置を戻す。
    fn sync(&mut self) -> io::Result<()> {
        self.ensure_header()?;
        let mut tail = [0u8; TAIL_LEN];
        tail[..2].copy_from_slice(&FINAL_BLOCK);
        tail[2..].copy_from_slice(&self.trailer());
        let rewind = self.rewind;
        let enc = self.enc()?;
        enc.flush()?;
        if let Some(rewind) = rewind {
            let w = enc.get_mut();
            w.write_all(&tail)?;
            rewind(w, TAIL_LEN)?;
        }
        Ok(())
    }
}

impl<W: Write + Seek> GzLogWriter<W> {
    /// `Seek`できる書き先（ファイル）用。sync flushのたびに仮の終わりの印を書く。
    pub fn new_seekable(inner: W) -> Self {
        Self::seekable_with_sync_interval(inner, SYNC_INTERVAL)
    }

    pub fn seekable_with_sync_interval(inner: W, sync_interval: Duration) -> Self {
        let mut w = Self::with_sync_interval(inner, sync_interval);
        w.rewind = Some(rewind_seek::<W>);
        w
    }
}

impl<W: Write> Write for GzLogWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.ensure_header()?;
        let n = self.enc()?.write(buf)?;
        self.crc.update(&buf[..n]);
        self.dirty |= n > 0;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        let due = self
            .last_sync
            .is_none_or(|t| t.elapsed() >= self.sync_interval);
        if self.dirty && due {
            self.sync()?;
            self.dirty = false;
            self.last_sync = Some(Instant::now());
        }
        Ok(())
    }
}

impl<W: Write> Drop for GzLogWriter<W> {
    fn drop(&mut self) {
        if self.enc.is_some() {
            let _ = self.close();
        }
    }
}

/// gzipで書くファイルの名前の末尾。ライターを開く側（dllの`open_output`）がこれで見分ける。
pub const GZ_EXT: &str = ".gz";

pub fn is_gz_name(name: &str) -> bool {
    name.ends_with(GZ_EXT)
}

/// gzipかどうか。先頭の2 B（RFC 1952）で見分ける。`0x1f`の1 Bだけで切れたものもgzipとみなす（CSVは`0x1f`で始まらない）。
pub fn is_gzip(bytes: &[u8]) -> bool {
    bytes.first() == Some(&0x1f) && bytes.get(1).is_none_or(|&b| b == 0x8b)
}

/// 終わりの印がなくても読めるところまで展開する。戻り値の`bool`は終わりの印まで届かなかったかどうか。
/// 中身が壊れているときも`MAX_DECODED`を越えたときも強制終了で切れたときと同じくそこまでの分とtrueを返す。
pub fn decode_lenient(bytes: &[u8]) -> (Vec<u8>, bool) {
    let mut dec = GzDecoder::new(bytes);
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match dec.read(&mut buf) {
            Ok(0) => return (out, false),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(_) => return (out, true),
        }
        // 小さな入力が巨大に伸びるgzipでメモリを使い切らないようにする。
        if out.len() > MAX_DECODED {
            return (out, true);
        }
    }
}

const MAX_DECODED: usize = 1 << 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogText {
    pub text: String,
    /// gzipの終わりの印まで読めずに最後の改行より後を捨てたかどうか。
    pub cut: bool,
}

impl LogText {
    pub fn cut_note(&self, name: &str) -> Option<String> {
        self.cut.then(|| {
            format!(
                "{name} は gzip の終わりの印が無い（古いバージョンのログ、または書いている途中で止まった）。最後の約 1 秒ぶんの行が欠けうる。読めた所までを使う"
            )
        })
    }
}

/// ログの中身を文字にする。gzipかどうかは拡張子でなく先頭のバイトで見分ける。切れたgzipは最後の改行までにする。UTF-8でなければ`InvalidData`。
pub fn text_from_bytes(bytes: Vec<u8>) -> io::Result<LogText> {
    let (raw, cut) = if is_gzip(&bytes) {
        decode_lenient(&bytes)
    } else {
        (bytes, false)
    };
    let mut raw = raw;
    if cut {
        let keep = raw.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        raw.truncate(keep);
    }
    let text = String::from_utf8(raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(LogText { text, cut })
}

pub fn read_log_text(path: &Path) -> io::Result<LogText> {
    text_from_bytes(std::fs::read(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 実物の形の合成の行（`seg,frame,p1,p2,delay,margin_us,wait_us`。実在のログは使わない）。
    fn net_rows(n: u32) -> String {
        let mut s = String::from("seg,frame,p1,p2,delay,margin_us,wait_us\n");
        let mut x: u32 = 12345;
        for f in 0..n {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let (p1, p2) = (x >> 16 & 0x03FF, x >> 6 & 0x03FF);
            s.push_str(&format!(
                "0,{f},{p1:04X},{p2:04X},3,{},{}\n",
                8_000 + (x >> 20) % 4_000,
                (x >> 3) % 700
            ));
        }
        s
    }

    fn gz_all(text: &str, interval: Duration) -> Vec<u8> {
        let mut w = GzLogWriter::with_sync_interval(Vec::new(), interval);
        w.write_all(text.as_bytes()).unwrap();
        w.finish().unwrap()
    }

    #[test]
    fn round_trip_equals_plain() {
        let text = net_rows(5_000);
        let gz = gz_all(&text, SYNC_INTERVAL);
        assert!(is_gzip(&gz));
        let back = text_from_bytes(gz).unwrap();
        assert_eq!(back.text, text);
        assert!(!back.cut);
        assert_eq!(back.cut_note("x"), None);
    }

    #[test]
    fn plain_text_passes_through() {
        let text = net_rows(10);
        let back = text_from_bytes(text.clone().into_bytes()).unwrap();
        assert_eq!(back, LogText { text, cut: false });
        assert_eq!(text_from_bytes(Vec::new()).unwrap().text, "");
    }

    #[test]
    fn killed_stream_keeps_rows_up_to_the_last_sync_flush() {
        use std::cell::RefCell;
        use std::rc::Rc;
        struct Shared(Rc<RefCell<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let sink = Rc::new(RefCell::new(Vec::new()));
        let mut w = GzLogWriter::with_sync_interval(Shared(Rc::clone(&sink)), Duration::ZERO);
        let first = net_rows(300);
        w.write_all(first.as_bytes()).unwrap();
        w.flush().unwrap();
        // flushの時点のbyte列 = 強制終了で残るファイル。
        let killed = sink.borrow().clone();
        // flushの後にまだ書く（killedには入らない）。
        w.write_all(b"0,9999,0000,0000,3,,0\n").unwrap();
        drop(w);
        let ended = sink.borrow().clone();
        assert!(ended.len() > killed.len());
        let back = text_from_bytes(killed.clone()).unwrap();
        assert!(back.cut, "終わりの印が無いのに cut = false");
        assert_eq!(back.text, first, "sync flush までの行が全部読めない");
        assert!(back.cut_note("x.csv.gz").unwrap().contains("x.csv.gz"));
        let done = text_from_bytes(ended).unwrap();
        assert!(!done.cut);
        assert!(done.text.ends_with("0,9999,0000,0000,3,,0\n"));
    }

    /// 終わりの印まで厳密に読む（CRC・長さも照合）。戻りは (本文, 印の後に余ったバイト数)。足りなければErr。
    fn strict(bytes: &[u8]) -> io::Result<(String, usize)> {
        let mut rest = bytes;
        let mut text = String::new();
        flate2::bufread::GzDecoder::new(&mut rest).read_to_string(&mut text)?;
        Ok((text, rest.len()))
    }

    #[test]
    fn seekable_file_is_a_complete_gzip_after_every_sync() {
        let mut w =
            GzLogWriter::seekable_with_sync_interval(io::Cursor::new(Vec::new()), Duration::ZERO);
        let (a, b) = (net_rows(300), net_rows(50));
        w.write_all(a.as_bytes()).unwrap();
        w.flush().unwrap();
        // 閉じずに止めたときのファイル。
        let snap1 = w.enc.as_ref().unwrap().get_ref().get_ref().clone();
        assert_eq!(
            strict(&snap1).unwrap(),
            (a.clone(), 0),
            "1 回目の sync の後"
        );
        w.write_all(b.as_bytes()).unwrap();
        w.flush().unwrap();
        let snap2 = w.enc.as_ref().unwrap().get_ref().get_ref().clone();
        let both = format!("{a}{b}");
        assert_eq!(
            strict(&snap2).unwrap(),
            (both.clone(), 0),
            "2 回目の sync の後"
        );
        assert!(!text_from_bytes(snap2).unwrap().cut);
        let end = w.finish().unwrap().into_inner();
        assert_eq!(strict(&end).unwrap(), (both, 0), "閉じた後に仮の残りがある");
    }

    #[test]
    fn seekable_close_right_after_a_sync_leaves_no_leftover_tail() {
        let mut w =
            GzLogWriter::seekable_with_sync_interval(io::Cursor::new(Vec::new()), Duration::ZERO);
        let a = net_rows(20);
        w.write_all(a.as_bytes()).unwrap();
        w.flush().unwrap();
        w.flush().unwrap();
        let end = w.finish().unwrap().into_inner();
        assert_eq!(strict(&end).unwrap(), (a, 0));
    }

    #[test]
    fn seekable_killed_between_syncs_keeps_the_last_sync() {
        let mut w =
            GzLogWriter::seekable_with_sync_interval(io::Cursor::new(Vec::new()), Duration::ZERO);
        let a = net_rows(300);
        w.write_all(a.as_bytes()).unwrap();
        w.flush().unwrap();
        // syncの後の書き込みはflushされない（強制終了で失う分）。
        w.write_all(net_rows(2_000).as_bytes()).unwrap();
        let killed = w.enc.as_ref().unwrap().get_ref().get_ref().clone();
        let back = text_from_bytes(killed).unwrap();
        assert!(back.text.starts_with(&a), "最後の sync までの行が読めない");
    }

    #[test]
    fn flush_without_new_data_writes_nothing() {
        let mut w =
            GzLogWriter::seekable_with_sync_interval(io::Cursor::new(Vec::new()), Duration::ZERO);
        w.write_all(net_rows(10).as_bytes()).unwrap();
        w.flush().unwrap();
        let before = w.enc.as_ref().unwrap().get_ref().get_ref().clone();
        for _ in 0..5 {
            w.flush().unwrap();
        }
        assert_eq!(w.enc.as_ref().unwrap().get_ref().get_ref(), &before);
    }

    #[test]
    fn the_first_flush_syncs_without_waiting_for_the_interval() {
        let mut w = GzLogWriter::seekable_with_sync_interval(
            io::Cursor::new(Vec::new()),
            Duration::from_secs(3600),
        );
        let a = net_rows(5);
        w.write_all(a.as_bytes()).unwrap();
        w.flush().unwrap();
        let snap = w.enc.as_ref().unwrap().get_ref().get_ref().clone();
        assert_eq!(strict(&snap).unwrap().0, a);
        w.write_all(net_rows(5).as_bytes()).unwrap();
        w.flush().unwrap();
        assert_eq!(
            w.enc.as_ref().unwrap().get_ref().get_ref(),
            &snap,
            "2 回目は間隔の内なので sync しない"
        );
    }

    #[test]
    fn plain_writer_without_seek_still_ends_with_the_trailer_on_drop() {
        use std::cell::RefCell;
        use std::rc::Rc;
        struct Shared(Rc<RefCell<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let sink = Rc::new(RefCell::new(Vec::new()));
        let a = net_rows(30);
        let mut w = GzLogWriter::with_sync_interval(Shared(Rc::clone(&sink)), Duration::ZERO);
        w.write_all(a.as_bytes()).unwrap();
        w.flush().unwrap();
        let killed = sink.borrow().clone();
        assert!(
            strict(&killed).is_err(),
            "Seek の無い書き先に仮の印を書いた"
        );
        drop(w);
        let ended = sink.borrow().clone();
        assert_eq!(strict(&ended).unwrap(), (a, 0));
    }

    #[test]
    fn cut_in_the_middle_of_a_row_drops_only_that_row() {
        let text = net_rows(2_000);
        let gz = gz_all(&text, Duration::ZERO);
        // 終わりの印8 Bを落とした上でさらに30 B削る（deflateの途中で切れる）。
        let cut = gz[..gz.len() - 8 - 30].to_vec();
        let back = text_from_bytes(cut).unwrap();
        assert!(back.cut);
        assert!(back.text.ends_with('\n'), "半端な行が残った");
        assert!(text.starts_with(&back.text));
        let (kept, all) = (back.text.lines().count(), text.lines().count());
        assert!(kept < all && kept > all - 100, "{kept} / {all}");
        for n in [0usize, 1, 2, 5, 10, 11] {
            let t = text_from_bytes(gz[..n].to_vec()).unwrap();
            assert_eq!(t.text, "", "{n} B");
        }
    }

    #[test]
    fn flush_is_rate_limited() {
        let rows = net_rows(200);
        let size_with = |interval: Duration| {
            let mut w = GzLogWriter::with_sync_interval(Vec::new(), interval);
            for line in rows.lines() {
                w.write_all(line.as_bytes()).unwrap();
                w.write_all(b"\n").unwrap();
                w.flush().unwrap();
            }
            w.finish().unwrap().len()
        };
        let (never, always) = (
            size_with(Duration::from_secs(3600)),
            size_with(Duration::ZERO),
        );
        assert!(
            always > never,
            "毎回の sync flush が増えない: {always} <= {never}"
        );
    }

    #[test]
    fn sync_flush_costs_little() {
        let text = net_rows(60 * 60 * 10);
        let size = |every: usize| {
            let mut w = GzLogWriter::with_sync_interval(Vec::new(), Duration::ZERO);
            for (i, line) in text.lines().enumerate() {
                w.write_all(line.as_bytes()).unwrap();
                w.write_all(b"\n").unwrap();
                if every != 0 && i % every == every - 1 {
                    w.flush().unwrap();
                }
            }
            w.finish().unwrap().len()
        };
        let (none, two_s, one_s) = (size(0), size(120), size(60));
        eprintln!(
            "sync flush なし {none} B / 2 秒ごと {two_s} B（{:+.2}%）/ 1 秒ごと {one_s} B（{:+.2}%）",
            (two_s as f64 / none as f64 - 1.0) * 100.0,
            (one_s as f64 / none as f64 - 1.0) * 100.0
        );
        assert!(one_s as f64 <= none as f64 * 1.08, "{one_s} / {none}");
    }

    #[test]
    fn synthetic_rows_shrink() {
        let text = net_rows(60 * 60 * 60);
        let gz = gz_all(&text, SYNC_INTERVAL);
        let r = gz.len() as f64 / text.len() as f64;
        eprintln!(
            "合成 _net_frames.csv: {} B → gzip {} B（{:.1}%。{} 行）",
            text.len(),
            gz.len(),
            r * 100.0,
            text.lines().count()
        );
        assert!(r < 0.5, "{r}");
    }

    #[test]
    fn read_log_text_reads_both_files() {
        let d = std::env::temp_dir().join(format!("higanr_gzlog_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let text = net_rows(100);
        std::fs::write(d.join("a.csv"), &text).unwrap();
        std::fs::write(d.join("a.csv.gz"), gz_all(&text, SYNC_INTERVAL)).unwrap();
        for n in ["a.csv", "a.csv.gz"] {
            assert_eq!(read_log_text(&d.join(n)).unwrap().text, text, "{n}");
        }
        assert!(read_log_text(&d.join("無い.csv.gz")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
