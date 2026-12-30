//! フレームごとの記録をCSVに書き、読み戻して集計する。DLLの書き出しのスレッドと後からCSVを集計する`pacing_sum`が使う。
//! - `FrameRow`: 1フレームの記録。CSVの1行になる
//! - `Splitter` → `Summarizer`: 行を受け取り、全体・進め方ごと・（進め方、コアの種類）ごとに集計する
//! - `Report` → `Summary`: 集計の結果。ログに書く行もここで作る
//! - `CpuClasses`: 論理CPUの効率クラス。性能コアと省電力コアのどちらで走ったかを分けるのに使う

use super::{DEFAULT_FPS, MIN_FPS, Mode, Phase};

/// 論理CPUの通し番号（`group × 64 + グループの中の番号`）。Windowsは論理CPUを最大64個ずつのグループに分けて番号を付ける。
/// 走っている論理CPU（GetCurrentProcessorNumberEx）と効率クラスの表（GetSystemCpuSetInformation）をこの番号で突き合わせる。
pub fn flat_cpu(group: u16, number: u8) -> u32 {
    group as u32 * 64 + number as u32
}

/// 論理CPUごとの効率クラス（`SYSTEM_CPU_SET_INFORMATION.EfficiencyClass`）。値が大きいほど速く、電力の効率は悪い。
/// 性能コアと省電力コアが混ざったPC（例i5-12600K）なら2種類、そうでなければ1種類になる見込み。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuClasses {
    /// （`flat_cpu`の番号、効率クラス）。番号の小さい順。
    cpus: Vec<(u32, u8)>,
}

impl CpuClasses {
    pub fn from_pairs(mut v: Vec<(u32, u8)>) -> CpuClasses {
        v.sort_unstable();
        v.dedup_by_key(|p| p.0);
        CpuClasses { cpus: v }
    }

    pub fn len(&self) -> usize {
        self.cpus.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cpus.is_empty()
    }

    pub fn class_of(&self, cpu: u32) -> Option<u8> {
        self.cpus
            .binary_search_by_key(&cpu, |p| p.0)
            .ok()
            .map(|i| self.cpus[i].1)
    }

    pub fn distinct(&self) -> Vec<u8> {
        let mut v: Vec<u8> = self.cpus.iter().map(|p| p.1).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    pub fn describe(&self) -> String {
        let parts: Vec<String> = self
            .distinct()
            .into_iter()
            .map(|c| {
                let n = self.cpus.iter().filter(|p| p.1 == c).count();
                format!("class {c} が {n} 個")
            })
            .collect();
        format!("論理 CPU {} 個: {}", self.cpus.len(), parts.join(" / "))
    }
}

/// `SYSTEM_CPU_SET_INFORMATION`の中のオフセット（winnt.hの並び）。DLLの`pacing_win`の検査がwindows-sysの`offset_of!`と突き合わせる。
/// `Size`は1件の大きさで、その分だけ進むと次の件がある。
pub const CPU_SET_OFF_SIZE: usize = 0;
pub const CPU_SET_OFF_TYPE: usize = 4;
pub const CPU_SET_OFF_GROUP: usize = 12;
pub const CPU_SET_OFF_LOGICAL_INDEX: usize = 14;
pub const CPU_SET_OFF_EFFICIENCY: usize = 18;
pub const CPU_SET_TYPE_CPU_SET: u32 = 0;

/// GetSystemCpuSetInformationが返したバイト列を読む。種類が`CPU_SET_TYPE_CPU_SET`でない件は飛ばす。大きさが8未満の件か残りをはみ出す件があれば誤り。
pub fn parse_cpu_sets(bytes: &[u8]) -> Result<CpuClasses, String> {
    let u32_at = |o: usize| -> u32 {
        u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]])
    };
    let mut v = Vec::new();
    let mut off = 0usize;
    while off < bytes.len() {
        if off + 8 > bytes.len() {
            return Err(format!("{off} バイト目の項目の先頭が欠落"));
        }
        let size = u32_at(off + CPU_SET_OFF_SIZE) as usize;
        if size < 8 || off + size > bytes.len() {
            return Err(format!(
                "{off} バイト目の項目の大きさ {size} が不一致（残り {}）",
                bytes.len() - off
            ));
        }
        if u32_at(off + CPU_SET_OFF_TYPE) == CPU_SET_TYPE_CPU_SET && size > CPU_SET_OFF_EFFICIENCY {
            let g = u16::from_le_bytes([
                bytes[off + CPU_SET_OFF_GROUP],
                bytes[off + CPU_SET_OFF_GROUP + 1],
            ]);
            let n = bytes[off + CPU_SET_OFF_LOGICAL_INDEX];
            v.push((flat_cpu(g, n), bytes[off + CPU_SET_OFF_EFFICIENCY]));
        }
        off += size;
    }
    Ok(CpuClasses::from_pairs(v))
}

/// 入力からPresentの直前までを走ったコアの種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CoreKind {
    Perf,
    Eff,
    /// 入力のときとPresentの直前で種類が違う。
    Mixed,
    /// 効率クラスが1種類しかないPC。
    Uniform,
    /// 効率クラスが分からない。
    Unknown,
}

pub const CORE_KINDS: [CoreKind; 5] = [
    CoreKind::Perf,
    CoreKind::Eff,
    CoreKind::Mixed,
    CoreKind::Uniform,
    CoreKind::Unknown,
];

impl CoreKind {
    pub fn name(self) -> &'static str {
        match self {
            CoreKind::Perf => "性能コア",
            CoreKind::Eff => "省電力コア",
            CoreKind::Mixed => "途中で入れ替わり",
            CoreKind::Uniform => "区別なし",
            CoreKind::Unknown => "不明",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// 入力のときの効率クラス`a`とPresentの直前の`b`からコアの種類を決める。`classes`（このPCにある効率クラス）の最大が性能コアで、ほかは省電力コア。
pub fn core_kind(a: Option<u8>, b: Option<u8>, classes: &[u8]) -> CoreKind {
    let (Some(&lo), Some(&hi)) = (classes.iter().min(), classes.iter().max()) else {
        return CoreKind::Unknown;
    };
    let (Some(a), Some(b)) = (a, b) else {
        return CoreKind::Unknown;
    };
    if lo == hi {
        return CoreKind::Uniform;
    }
    let kind = |c: u8| {
        if c >= hi {
            CoreKind::Perf
        } else {
            CoreKind::Eff
        }
    };
    if kind(a) == kind(b) {
        kind(a)
    } else {
        CoreKind::Mixed
    }
}

/// 1フレームの記録。時刻はQPCの値で、0は「記録なし」。Presentは画面の差し替え。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameRow {
    pub frame: u32,
    /// このツールが期限を決めたかどうか。falseならゲーム自身の時計に任せたフレーム。
    pub paced: bool,
    pub deadline: u64,
    /// フレームの始まりに最初に来た時刻と来た回数。期限を待つ間は何度も来る。
    pub first_head: u64,
    pub head_calls: u32,
    pub sleeps: u32,
    /// フレームを始めた時刻とそのとき期限を過ぎていたかどうか。
    pub start: u64,
    pub late: bool,
    /// 基点を取り直したかどうか（`Pace::deadline`）。
    pub rebased: bool,
    /// 飛ばした格子点の数（`Pace::started`）。
    pub skipped: u32,
    /// 入力の地点を通った回数。
    pub inputs: u32,
    /// ゲームのtickのカウンタ（Supervisorの`+0x454`）。最初に入力の地点を通ったときの値。
    pub sup_frame: u32,
    /// 最初に入力の地点を通った時刻。
    pub input: u64,
    pub present_begin: u64,
    pub present_end: u64,
    pub phase: Option<Phase>,
    /// フレームの始まり・入力の地点・Presentの直前に走っていた論理CPU（`flat_cpu`）とその効率クラス。
    pub head_cpu: Option<u32>,
    pub input_cpu: Option<u32>,
    pub present_cpu: Option<u32>,
    pub head_eff: Option<u8>,
    pub input_eff: Option<u8>,
    pub present_eff: Option<u8>,
    /// ゲームのスレッドがCPUで走った周期（CPUのサイクル）の累計（QueryThreadCycleTime）。最初に入力の地点を通ったときとPresentの直前の値。0は「記録なし」。
    /// 入力の地点ではQPCの後に、Presentの直前ではQPCの前に取る。周期を数える区間がQPCの区間の内側に入る。
    pub input_cycles: u64,
    pub present_cycles: u64,
    /// このフレームの始まりで読んだ「1フレームの長さを変える要求」（ppm。正 = 長くする）。rollbackの時刻合わせが出す。要求がなければ0。
    /// ゲーム自身に任せたフレームでは要求を捨てるが値は残す。捨てたことは`glide_moved`が0になっていることで分かる。
    pub glide_req_ppm: i32,
    /// 期限を実際にずらした量（カウント。符号つき）。ずらさなかったフレームは0。CSVにはµs（小数1桁）で書く。
    pub glide_moved: i64,
    /// `b-hybrid`で寝るか譲るかを決めたときの余裕（µs。`pacing_hybrid::Doze::margin_us`）のこのフレームでの最大。決める場面がなかったフレームは0。
    pub hybrid_margin_us: u32,
    /// `b-hybrid`で寝過ごした時間（µs。実際に寝た長さ − 頼んだ長さ。早く起きたら0）のこのフレームでの最大。
    /// 寝なかったフレームとこの列がない古いCSVは`None`（CSVでは空）。
    pub oversleep_us: Option<u32>,
}

/// CSVの1行目。新しい列は後ろに足してきたので古いCSVは後ろの列がない（`parse_csv`はどちらも読む）。
/// 「計算」の列は記録から出した値で、読み戻すときは使わない。
/// - 1〜15列: 記録（`frame`〜`present_end_qpc`）
/// - 16〜19列: 計算（µs）
/// - 20〜28列: 記録（`phase`〜`present_cycles`）
/// - 29〜30列: 計算（周期）
/// - 31〜32列: 時刻合わせの記録。`glide_moved_us`は`glide_moved`をµsにした値
/// - 33〜34列: `b-hybrid`の記録
/// - 35列: 計算（1つ前の行との`present_cycles`の差）
pub const CSV_HEADER: &str = "frame,paced,deadline_qpc,first_head_qpc,head_calls,sleeps,start_qpc,late,rebased,skipped,inputs,sup_frame,input_qpc,present_begin_qpc,present_end_qpc,wake_late_us,input_to_present_us,present_us,period_us,phase,head_cpu,head_eff,input_cpu,input_eff,present_cpu,present_eff,input_cycles,present_cycles,input_to_present_cycles,cycles_per_us,glide_req_ppm,glide_moved_us,hybrid_margin_us,oversleep_us,frame_cycles";
const CSV_RAW_COLUMNS: usize = 15;
/// `phase`から後ろがない古いCSVの列の数（記録15 + µs 4）。
const CSV_OLD_COLUMNS: usize = 19;
const CSV_NEW_RAW_COLUMNS: usize = 9;
const CSV_NEW_COLUMNS: usize = CSV_OLD_COLUMNS + CSV_NEW_RAW_COLUMNS;
const CSV_NEW_DERIVED_COLUMNS: usize = 2;
/// 時刻合わせの2列が始まる位置（0始まり）とその2列までを数えた列の数。古いCSV（28列か30列）にはこの2列がない。
const CSV_GLIDE_AT: usize = CSV_NEW_COLUMNS + CSV_NEW_DERIVED_COLUMNS;
const CSV_GLIDE_COLUMNS: usize = CSV_GLIDE_AT + 2;
/// `b-hybrid`の3列（記録2 + 計算1）が始まる位置（0始まり）とその3列までを数えた列の数。古いCSV（32列まで）にはこの3列がない。
const CSV_HYBRID_AT: usize = CSV_GLIDE_COLUMNS;
const CSV_HYBRID_COLUMNS: usize = CSV_HYBRID_AT + 3;

/// 集計で「1フレームの長さを変えた」と数える最小の要求（ppm。0.1% = 60 fpsで約17 µs）。
/// もっと小さい要求は毎フレーム出るので数えるとほぼ全部のフレームになって意味がない。DLLの本ログと`pacing_sum`が同じ値で数える。
pub const GLIDE_COUNT_PPM: u32 = 1_000;

/// カウントをµsの文字（小数1桁）にする。
pub fn us_text(ticks: i64, qpf: u64) -> String {
    if qpf == 0 {
        return String::new();
    }
    let tenths = (ticks as i128 * 10_000_000 / qpf as i128) as i64;
    let sign = if tenths < 0 { "-" } else { "" };
    let a = tenths.unsigned_abs();
    format!("{sign}{}.{}", a / 10, a % 10)
}

/// `us_text`の逆。小数1桁のµsの文字をいちばん近いカウントに戻す（ちょうど0.5カウントなら絶対値が大きい側）。`qpf`が0か文字が読めなければ`None`。
fn us_text_to_ticks(text: &str, qpf: u64) -> Option<i64> {
    if qpf == 0 {
        return None;
    }
    let (neg, body) = match text.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, text),
    };
    let (int, frac) = body.split_once('.')?;
    if int.is_empty()
        || frac.len() != 1
        || !int.bytes().all(|c| c.is_ascii_digit())
        || !frac.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let tenths = int.parse::<i128>().ok()? * 10 + i128::from(frac.parse::<u8>().ok()?);
    let ticks = (tenths * qpf as i128 + 5_000_000) / 10_000_000;
    let v = i64::try_from(ticks).ok()?;
    Some(if neg { -v } else { v })
}

fn diff(a: u64, b: u64) -> i64 {
    (a as i128 - b as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

impl FrameRow {
    /// 期限からフレームを始めるまでの遅れ（カウント）。
    pub fn wake_late(&self) -> Option<i64> {
        (self.paced && self.deadline != 0 && self.start != 0)
            .then(|| diff(self.start, self.deadline))
    }

    /// 入力からPresentの直前までの時間（カウント）。
    pub fn input_to_present(&self) -> Option<i64> {
        (self.inputs > 0 && self.input != 0 && self.present_begin != 0)
            .then(|| diff(self.present_begin, self.input))
    }

    /// 入力からPresentが終わるまでの時間（カウント）。
    pub fn input_to_present_end(&self) -> Option<i64> {
        (self.inputs > 0 && self.input != 0 && self.present_end != 0)
            .then(|| diff(self.present_end, self.input))
    }

    /// Presentにかかった時間（カウント）。
    pub fn present_len(&self) -> Option<i64> {
        (self.present_begin != 0 && self.present_end != 0)
            .then(|| diff(self.present_end, self.present_begin))
    }

    pub fn input_to_present_cycles(&self) -> Option<i64> {
        (self.inputs > 0 && self.input_cycles != 0 && self.present_cycles != 0)
            .then(|| diff(self.present_cycles, self.input_cycles))
    }

    /// 入力からPresentの直前までの「周期 ÷ µs」（切り捨て）。その間ゲームのスレッドがどれだけCPUで走っていたかを見る。
    /// 周期はスレッドがCPUに載っている間だけ数えられる。ずっと走っていれば周期を数える速さ（TSCのMHzのはず。推定）に近く、寝たり追い出されたりした時間の割合だけ小さくなる。
    /// コアの周波数が下がってもTSCで数えているなら値は下がらない（推定）。
    pub fn cycles_per_us(&self, qpf: u64) -> Option<i64> {
        let c = self.input_to_present_cycles()?;
        let t = self.input_to_present()?;
        if t <= 0 || qpf == 0 {
            return None;
        }
        let v = c as i128 * qpf as i128 / (t as i128 * 1_000_000);
        Some(v.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
    }

    /// CSVの1行。`prev`は1つ前の行で、Presentの間隔と`frame_cycles`の計算に使う。
    pub fn csv_line(&self, prev: Option<&FrameRow>, qpf: u64) -> String {
        let opt = |v: Option<i64>| v.map(|t| us_text(t, qpf)).unwrap_or_default();
        let num = |v: Option<u64>| v.map(|x| x.to_string()).unwrap_or_default();
        let nz = |v: u64| (v != 0).then_some(v);
        let period = prev
            .filter(|p| p.frame.wrapping_add(1) == self.frame && p.present_begin != 0)
            .filter(|_| self.present_begin != 0)
            .map(|p| diff(self.present_begin, p.present_begin));
        let old = format!(
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            self.frame,
            self.paced as u8,
            self.deadline,
            self.first_head,
            self.head_calls,
            self.sleeps,
            self.start,
            self.late as u8,
            self.rebased as u8,
            self.skipped,
            self.inputs,
            self.sup_frame,
            self.input,
            self.present_begin,
            self.present_end,
            opt(self.wake_late()),
            opt(self.input_to_present()),
            opt(self.present_len()),
            opt(period),
        );
        let new = [
            self.phase.map(|p| p.name().to_string()).unwrap_or_default(),
            num(self.head_cpu.map(u64::from)),
            num(self.head_eff.map(u64::from)),
            num(self.input_cpu.map(u64::from)),
            num(self.input_eff.map(u64::from)),
            num(self.present_cpu.map(u64::from)),
            num(self.present_eff.map(u64::from)),
            num(nz(self.input_cycles)),
            num(nz(self.present_cycles)),
            self.input_to_present_cycles()
                .map(|c| c.to_string())
                .unwrap_or_default(),
            self.cycles_per_us(qpf)
                .map(|c| c.to_string())
                .unwrap_or_default(),
        ];
        // 時刻合わせの列は要求がなくても空にせずに0と書く。空にすると列のない古いCSVと見分けが付かない。
        // b-hybridの余裕も決める場面がなければ0と書く。寝過ごしは寝なかったフレームを空にする（0は「寝て、寝過ごさなかった」）。
        format!(
            "{old},{},{},{},{},{},{}",
            new.join(","),
            self.glide_req_ppm,
            us_text(self.glide_moved, qpf),
            self.hybrid_margin_us,
            num(self.oversleep_us.map(u64::from)),
            self.frame_cycles(prev)
                .map(|c| c.to_string())
                .unwrap_or_default()
        )
    }

    /// 1フレームにゲームのスレッドがCPUで走った周期（1つ前の行の`present_cycles`との差）。番号が続いていて両方に記録があるときだけ。
    /// 寝ていた時間は数えないので回り続ける`b-spin`と寝る`b-hybrid`で処理の重さを比べられる。
    pub fn frame_cycles(&self, prev: Option<&FrameRow>) -> Option<i64> {
        let p = prev.filter(|p| p.frame.wrapping_add(1) == self.frame)?;
        (p.present_cycles != 0 && self.present_cycles != 0)
            .then(|| diff(self.present_cycles, p.present_cycles))
    }

    /// CSVの1行を読む。ヘッダの行・`#`の行・空の行は`None`。「計算」の列は読まない（`CSV_HEADER`）。
    /// 古いCSVも読み、ない列は「記録なし」にする。足した列の途中で切れた行は断る。
    /// `glide_moved`は0のまま。µsからカウントへ戻すにはQPFが要るので`parse_csv_at`を使う。
    pub fn parse_csv(line: &str) -> Result<Option<FrameRow>, String> {
        Self::parse_csv_at(line, 0)
    }

    /// `parse_csv`に加えて`glide_moved_us`を`qpf`でカウントに戻して`glide_moved`に入れる。`qpf`が0なら戻さない。
    /// いちばん近いカウントに丸めるのでQPFが10 MHzを越える（1カウントが0.1 µsより短い）と元の値と1つ違うことがある。
    pub fn parse_csv_at(line: &str, qpf: u64) -> Result<Option<FrameRow>, String> {
        let t = line.trim();
        if t.is_empty() || t.starts_with("frame,") || t.starts_with('#') {
            return Ok(None);
        }
        let cols: Vec<&str> = t.split(',').collect();
        if cols.len() < CSV_RAW_COLUMNS {
            return Err(format!(
                "列が {} 個（{CSV_RAW_COLUMNS} 個以上のはず）",
                cols.len()
            ));
        }
        if cols.len() > CSV_OLD_COLUMNS && cols.len() < CSV_NEW_COLUMNS {
            return Err(format!(
                "列が {} 個（足す前の {CSV_OLD_COLUMNS} 個までか、足した後の {CSV_NEW_COLUMNS} 個以上のはず）",
                cols.len()
            ));
        }
        if cols.len() == CSV_GLIDE_COLUMNS - 1 {
            return Err(format!(
                "列が {} 個（寄せの列の前の {CSV_GLIDE_AT} 個か、後の {CSV_GLIDE_COLUMNS} 個のはず）",
                cols.len()
            ));
        }
        if cols.len() > CSV_GLIDE_COLUMNS && cols.len() < CSV_HYBRID_COLUMNS {
            return Err(format!(
                "列が {} 個（b-hybrid の列の前の {CSV_GLIDE_COLUMNS} 個か、後の {CSV_HYBRID_COLUMNS} 個のはず）",
                cols.len()
            ));
        }
        let u = |i: usize| -> Result<u64, String> {
            cols[i]
                .parse::<u64>()
                .map_err(|_| format!("{} 列目 {:?} が数でない", i + 1, cols[i]))
        };
        let u32c = |i: usize| -> Result<u32, String> {
            u32::try_from(u(i)?).map_err(|_| format!("{} 列目が大きすぎる", i + 1))
        };
        let b = |i: usize| -> Result<bool, String> {
            match cols[i] {
                "0" => Ok(false),
                "1" => Ok(true),
                v => Err(format!("{} 列目 {v:?} は 0 か 1", i + 1)),
            }
        };
        let mut r = FrameRow {
            frame: u32c(0)?,
            paced: b(1)?,
            deadline: u(2)?,
            first_head: u(3)?,
            head_calls: u32c(4)?,
            sleeps: u32c(5)?,
            start: u(6)?,
            late: b(7)?,
            rebased: b(8)?,
            skipped: u32c(9)?,
            inputs: u32c(10)?,
            sup_frame: u32c(11)?,
            input: u(12)?,
            present_begin: u(13)?,
            present_end: u(14)?,
            ..Default::default()
        };
        if cols.len() >= CSV_NEW_COLUMNS {
            let opt_u32 = |i: usize| -> Result<Option<u32>, String> {
                if cols[i].is_empty() {
                    Ok(None)
                } else {
                    u32c(i).map(Some)
                }
            };
            let opt_u8 = |i: usize| -> Result<Option<u8>, String> {
                match opt_u32(i)? {
                    None => Ok(None),
                    Some(v) => u8::try_from(v)
                        .map(Some)
                        .map_err(|_| format!("{} 列目が大きすぎる", i + 1)),
                }
            };
            let opt_u64 =
                |i: usize| -> Result<u64, String> { if cols[i].is_empty() { Ok(0) } else { u(i) } };
            let o = CSV_OLD_COLUMNS;
            r.phase = match cols[o] {
                "" => None,
                v => Some(Phase::from_name(v).ok_or(format!(
                    "{} 列目 {v:?} は game / b / b-spin / b-hybrid",
                    o + 1
                ))?),
            };
            r.head_cpu = opt_u32(o + 1)?;
            r.head_eff = opt_u8(o + 2)?;
            r.input_cpu = opt_u32(o + 3)?;
            r.input_eff = opt_u8(o + 4)?;
            r.present_cpu = opt_u32(o + 5)?;
            r.present_eff = opt_u8(o + 6)?;
            r.input_cycles = opt_u64(o + 7)?;
            r.present_cycles = opt_u64(o + 8)?;
        }
        if cols.len() >= CSV_GLIDE_COLUMNS {
            let c = cols[CSV_GLIDE_AT];
            r.glide_req_ppm = c
                .parse::<i32>()
                .map_err(|_| format!("{} 列目 {c:?} が整数でない", CSV_GLIDE_AT + 1))?;
            if qpf != 0 {
                let c = cols[CSV_GLIDE_AT + 1];
                r.glide_moved = us_text_to_ticks(c, qpf).ok_or(format!(
                    "{} 列目 {c:?} が µs（小数 1 桁）でない",
                    CSV_GLIDE_AT + 2
                ))?;
            }
        }
        if cols.len() >= CSV_HYBRID_COLUMNS {
            r.hybrid_margin_us = u32c(CSV_HYBRID_AT)?;
            r.oversleep_us = if cols[CSV_HYBRID_AT + 1].is_empty() {
                None
            } else {
                Some(u32c(CSV_HYBRID_AT + 1)?)
            };
        }
        Ok(Some(r))
    }
}

/// CSVの先頭の`#`の行。後から集計するのに要る設定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preamble {
    pub qpf: u64,
    pub mode: Mode,
    /// このPCにある効率クラス。
    pub eff_classes: Vec<u8>,
    pub cycle_secs: Option<u64>,
}

impl Preamble {
    pub fn new(qpf: u64, mode: Mode) -> Preamble {
        Preamble {
            qpf,
            mode,
            eff_classes: Vec::new(),
            cycle_secs: None,
        }
    }
}

pub fn csv_preamble(p: &Preamble) -> String {
    let mut s = format!("# qpf={} mode={}", p.qpf, p.mode.name());
    if !p.eff_classes.is_empty() {
        let v: Vec<String> = p.eff_classes.iter().map(|c| c.to_string()).collect();
        s.push_str(&format!(" eff_classes={}", v.join(",")));
    }
    if let Some(c) = p.cycle_secs {
        s.push_str(&format!(" cycle_secs={c}"));
    }
    s
}

pub fn parse_preamble(line: &str) -> Option<Preamble> {
    let rest = line.trim().strip_prefix("# ")?;
    let mut qpf = None;
    let mut mode = None;
    let mut eff_classes = Vec::new();
    let mut cycle_secs = None;
    for kv in rest.split_whitespace() {
        match kv.split_once('=') {
            Some(("qpf", v)) => qpf = v.parse::<u64>().ok(),
            Some(("mode", v)) => mode = Mode::from_name(v).filter(|m| m.name() == v),
            Some(("eff_classes", v)) => {
                eff_classes = v
                    .split(',')
                    .map(|c| c.parse::<u8>().ok())
                    .collect::<Option<Vec<u8>>>()?;
            }
            Some(("cycle_secs", v)) => cycle_secs = Some(v.parse::<u64>().ok()?),
            _ => {}
        }
    }
    Some(Preamble {
        qpf: qpf?,
        mode: mode?,
        eff_classes,
        cycle_secs,
    })
}

/// `_pacing.csv`の本文を集計する（`pacing_sum`が使う）。最初の`#`の行がないか読めない行があれば誤り（行の番号つき）。
/// `fps`はその実行のペース（CSVには書いていない）。`frames`を渡すとその番号の範囲（両端を含む）の行だけを集計する。マッチの中だけを見るときに使う。
pub fn summarize_csv(
    text: &str,
    fps: u64,
    frames: Option<(u32, u32)>,
) -> Result<(Preamble, Report), String> {
    let mut lines = text.lines();
    let first = lines.next().ok_or("空のファイル")?;
    let pre =
        parse_preamble(first).ok_or(format!("1 行目が「# qpf=… mode=…」でない: {first:?}"))?;
    let mut s = Splitter::new(pre.qpf, fps, &pre.eff_classes, pre.mode.fixed_phase());
    for (i, l) in lines.enumerate() {
        if let Some(r) =
            FrameRow::parse_csv_at(l, pre.qpf).map_err(|e| format!("{} 行目: {e}", i + 2))?
            && frames.is_none_or(|(a, b)| (a..=b).contains(&r.frame))
        {
            s.push(&r);
        }
    }
    Ok((pre, s.finish()))
}

/// 値の分布。`p50`などは小さい順に並べたときの分位点。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Dist {
    pub n: usize,
    pub min: i64,
    pub p50: i64,
    pub p95: i64,
    pub p99: i64,
    pub max: i64,
    pub mean: f64,
}

/// 小さい順に並べた値の`p`%点。補間せずに並びの中の値を返す。
pub fn percentile(sorted: &[i64], p: u32) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let n = sorted.len();
    let rank = (p as usize * n).div_ceil(100).clamp(1, n);
    Some(sorted[rank - 1])
}

impl Dist {
    pub fn of(mut v: Vec<i64>) -> Option<Dist> {
        if v.is_empty() {
            return None;
        }
        v.sort_unstable();
        let sum: i128 = v.iter().map(|&x| x as i128).sum();
        Some(Dist {
            n: v.len(),
            min: v[0],
            p50: percentile(&v, 50)?,
            p95: percentile(&v, 95)?,
            p99: percentile(&v, 99)?,
            max: v[v.len() - 1],
            mean: sum as f64 / v.len() as f64,
        })
    }

    /// カウントの分布をµsに直して1行にする。
    pub fn text(&self, qpf: u64) -> String {
        let mean_us = self.mean * 1_000_000.0 / qpf as f64;
        format!(
            "n = {}、p50 {} / p95 {} / p99 {} / max {} µs（最小 {} µs、平均 {:.1} µs）",
            self.n,
            us_text(self.p50, qpf),
            us_text(self.p95, qpf),
            us_text(self.p99, qpf),
            us_text(self.max, qpf),
            us_text(self.min, qpf),
            mean_us
        )
    }

    /// `text`と同じ形で値を直さずに単位`unit`を付ける。
    pub fn text_plain(&self, unit: &str) -> String {
        format!(
            "n = {}、p50 {} / p95 {} / p99 {} / max {} {unit}（最小 {} {unit}、平均 {:.1} {unit}）",
            self.n, self.p50, self.p95, self.p99, self.max, self.min, self.mean
        )
    }
}

/// 1つの`Series`に残すサンプルの上限。60 fpsなら約36分まで間引かない。台本の計測（`observe::SCRIPT_MAX_SECONDS`）はこれより短い。
/// 1列は8 B × 131,072 = 1 MiBで、列は9本なので1つの集計で最大9 MiB。32ビットのゲームのプロセスに置くので小さくしてある。
/// 上限がないと12時間で1つの集計に約190 MB使う（推定）。
/// 2の冪なら`Vec`が倍々に伸びて容量が上限ちょうどに収まる。そうでないと余分に確保する。
pub const SERIES_CAP: usize = 1 << 17;

/// 分位点を出すためのサンプルの列。件数・最小・最大・合計は全件で数え、サンプルだけを上限（`SERIES_CAP`）に収める。
/// 上限に着いたら1つおきに捨てて半分にし、その後は2倍の間隔で残す。残るのは全体から等間隔に取ったサンプルになる。乱数を使わないので同じ入力なら同じ結果になる。
/// 上限に着くまでは全件が残るので`Dist::of`と同じ値を返す。
#[derive(Debug, Clone)]
pub(super) struct Series {
    pub(super) samples: Vec<i64>,
    cap: usize,
    /// 何件に1件を残しているか。1なら間引いていない。
    pub(super) stride: u64,
    /// 受け取った全件の数。
    pub(super) n: u64,
    min: i64,
    max: i64,
    sum: i128,
}

impl Default for Series {
    fn default() -> Series {
        Series::with_cap(SERIES_CAP)
    }
}

impl Series {
    /// `cap`は偶数に切り下げる（2以上）。間引いた後の残し方が偶数を前提にしている（`push`）。
    pub(super) fn with_cap(cap: usize) -> Series {
        Series {
            samples: Vec::new(),
            cap: (cap & !1).max(2),
            stride: 1,
            n: 0,
            min: 0,
            max: 0,
            sum: 0,
        }
    }

    pub(super) fn push(&mut self, v: i64) {
        if self.n == 0 {
            (self.min, self.max) = (v, v);
        } else {
            self.min = self.min.min(v);
            self.max = self.max.max(v);
        }
        self.sum += i128::from(v);
        if self.n.is_multiple_of(self.stride) {
            if self.samples.len() >= self.cap {
                // ここに来るのは n = cap × stride のとき。capは偶数なのでnは 2 × stride の倍数で、今の値は間隔を2倍にした後も残す番号に当たる。
                let mut i = 0usize;
                self.samples.retain(|_| {
                    i += 1;
                    i % 2 == 1
                });
                self.stride *= 2;
            }
            self.samples.push(v);
        }
        self.n += 1;
    }

    pub(super) fn is_thinned(&self) -> bool {
        self.stride > 1
    }

    pub(super) fn dist(&self) -> Option<Dist> {
        if self.n == 0 {
            return None;
        }
        let mut v = self.samples.clone();
        v.sort_unstable();
        Some(Dist {
            n: self.n as usize,
            min: self.min,
            p50: percentile(&v, 50)?,
            p95: percentile(&v, 95)?,
            p99: percentile(&v, 99)?,
            max: self.max,
            mean: self.sum as f64 / self.n as f64,
        })
    }
}

/// 1つの集計の途中の値。`push`で行を受け取り、`finish`で`Summary`にする。
#[derive(Debug, Clone, Default)]
pub struct Summarizer {
    qpf: u64,
    fps: u64,
    classes: Vec<u8>,
    title: Option<String>,
    rows: usize,
    paced: usize,
    pub(super) periods: Series,
    wake: Series,
    pub(super) in_to_begin: Series,
    in_to_end: Series,
    present: Series,
    cycles_per_us: Series,
    kinds: [usize; 5],
    cpu_pairs: usize,
    cpu_moved: usize,
    late: usize,
    rebased: usize,
    skipped: u64,
    no_input: usize,
    sleeps: u64,
    head_calls: u64,
    gaps: usize,
    long_periods: usize,
    first_begin: Option<(u32, u64)>,
    last_begin: Option<(u32, u64)>,
    prev: Option<FrameRow>,
    glide: GlideTally,
    frame_cycles: Series,
    fc_sum: i128,
    fc_ticks: i128,
    margins: Series,
    oversleeps: Series,
    late_after_sleep: usize,
}

/// 時刻合わせ（1フレームの長さを変える要求）の集計。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GlideTally {
    /// 要求が0でなかったフレームの数。`counted`はそのうち`GLIDE_COUNT_PPM`以上、`at_cap`は既定の上限（`GlideParams::DEFAULT`）以上の数。
    pub nonzero: usize,
    pub counted: usize,
    pub at_cap: usize,
    pub max_abs_ppm: u32,
    /// 要求があったのにずらさなかったフレームの数。
    pub unapplied: usize,
    /// ずらした量（カウント）の絶対値の合計と符号つきの合計。
    pub moved_abs: u64,
    pub moved_net: i64,
}

impl GlideTally {
    fn add(&mut self, r: &FrameRow) {
        self.moved_abs = self.moved_abs.saturating_add(r.glide_moved.unsigned_abs());
        self.moved_net = self.moved_net.saturating_add(r.glide_moved);
        if r.glide_req_ppm == 0 {
            return;
        }
        let a = r.glide_req_ppm.unsigned_abs();
        self.nonzero += 1;
        if a >= GLIDE_COUNT_PPM {
            self.counted += 1;
        }
        if a >= crate::rollback::GlideParams::DEFAULT.max_ppm.unsigned_abs() {
            self.at_cap += 1;
        }
        self.max_abs_ppm = self.max_abs_ppm.max(a);
        if r.glide_moved == 0 {
            self.unapplied += 1;
        }
    }
}

/// `b-hybrid`の集計。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HybridTally {
    pub margin: Option<Dist>,
    pub oversleep: Option<Dist>,
    /// 寝たフレームのうち始めたときに期限を過ぎていた数。
    pub late_after_sleep: usize,
    pub frame_cycles: Option<Dist>,
    /// ゲームのスレッドの使用率の見込み（論理コア1つを使い切ると1.0）。走った周期の合計 ÷（かかった時間 × 周期を数える速さ）。
    /// 周期を数える速さには`cycles_per_us`の中央値を使う。入力からPresentの直前まではスレッドがほぼCPUに載り続けているとみなす。
    pub busy: Option<f64>,
}

/// 集計の結果。ログの行は`lines`が作る。
#[derive(Debug, Clone)]
pub struct Summary {
    pub qpf: u64,
    pub target_fps: u64,
    pub title: Option<String>,
    pub rows: usize,
    pub paced: usize,
    pub period: Option<Dist>,
    /// 1.5周期より長いPresentの間隔の数。
    pub long_periods: usize,
    /// フレームの番号が飛んだ所の数。
    pub gaps: usize,
    pub wake_late: Option<Dist>,
    pub late: usize,
    pub rebased: usize,
    pub skipped: u64,
    pub sleeps: u64,
    pub head_calls: u64,
    pub input_to_present: Option<Dist>,
    pub input_to_present_end: Option<Dist>,
    pub present_len: Option<Dist>,
    pub cycles_per_us: Option<Dist>,
    /// コアの種類ごとのフレームの数（`CORE_KINDS`の順）。
    pub kinds: [usize; 5],
    /// 入力とPresentの直前の両方で論理CPUが分かったフレームの数。`cpu_moved`はそのうち違う論理CPUだった数。
    pub cpu_pairs: usize,
    pub cpu_moved: usize,
    /// 入力からPresentの直前までの時間が出せなかったフレームの数。
    pub no_input: usize,
    /// 最初と最後のPresentから出したfps。全体の集計でだけ出す。
    pub fps: Option<f64>,
    /// 時刻合わせの集計。古いCSVと時刻合わせのない実行では全部0になり、`lines`は行を書かない。
    pub glide: GlideTally,
    pub hybrid: HybridTally,
    /// 間引いた列（列の名前、何件に1件を残したか、残した件数、全件の数）。ここにある列のp50・p95・p99は近似。空なら全部正確（`Series`）。
    pub thinned: Vec<(&'static str, u64, usize, u64)>,
}

impl Summarizer {
    pub fn new(qpf: u64, fps: u64) -> Summarizer {
        Summarizer {
            qpf,
            fps: if fps == 0 { DEFAULT_FPS } else { fps },
            ..Default::default()
        }
    }

    pub fn with_classes(mut self, classes: &[u8]) -> Summarizer {
        self.classes = classes.to_vec();
        self
    }

    fn titled(mut self, title: String) -> Summarizer {
        self.title = Some(title);
        self
    }

    pub fn push(&mut self, r: &FrameRow) {
        let (period, gap) = period_from(self.prev.as_ref(), r);
        let fc = r.frame_cycles(self.prev.as_ref());
        self.add(r, period, gap, fc);
    }

    fn add(&mut self, r: &FrameRow, period: Option<i64>, gap: bool, fc: Option<i64>) {
        self.rows += 1;
        if r.paced {
            self.paced += 1;
            self.head_calls += r.head_calls as u64;
            self.sleeps += r.sleeps as u64;
        }
        if r.late {
            self.late += 1;
        }
        if r.rebased {
            self.rebased += 1;
        }
        self.skipped += r.skipped as u64;
        if let Some(w) = r.wake_late() {
            self.wake.push(w);
        }
        match r.input_to_present() {
            Some(t) => self.in_to_begin.push(t),
            None => self.no_input += 1,
        }
        if let Some(t) = r.input_to_present_end() {
            self.in_to_end.push(t);
        }
        if let Some(t) = r.present_len() {
            self.present.push(t);
        }
        if let Some(c) = r.cycles_per_us(self.qpf) {
            self.cycles_per_us.push(c);
        }
        self.kinds[core_kind(r.input_eff, r.present_eff, &self.classes).index()] += 1;
        if let (Some(a), Some(b)) = (r.input_cpu, r.present_cpu) {
            self.cpu_pairs += 1;
            if a != b {
                self.cpu_moved += 1;
            }
        }
        if gap {
            self.gaps += 1;
        }
        if let Some(p) = period {
            self.periods.push(p);
            if p > self.long_limit() {
                self.long_periods += 1;
            }
        }
        if r.present_begin != 0 {
            if self.first_begin.is_none() {
                self.first_begin = Some((r.frame, r.present_begin));
            }
            self.last_begin = Some((r.frame, r.present_begin));
        }
        self.glide.add(r);
        self.hybrid_add(r, period, fc);
        self.prev = Some(*r);
    }

    fn hybrid_add(&mut self, r: &FrameRow, period: Option<i64>, fc: Option<i64>) {
        if r.hybrid_margin_us > 0 {
            self.margins.push(i64::from(r.hybrid_margin_us));
        }
        if let Some(o) = r.oversleep_us {
            self.oversleeps.push(i64::from(o));
            if r.late {
                self.late_after_sleep += 1;
            }
        }
        if let Some(c) = fc {
            self.frame_cycles.push(c);
            if let Some(p) = period {
                self.fc_sum += i128::from(c);
                self.fc_ticks += i128::from(p);
            }
        }
    }

    /// これより長いPresentの間隔を「長い周期」と数える（1.5周期）。
    fn long_limit(&self) -> i64 {
        (self.qpf as i128 * 3 / (2 * self.fps.max(MIN_FPS) as i128)) as i64
    }

    fn thinned(&self) -> Vec<(&'static str, u64, usize, u64)> {
        [
            ("周期", &self.periods),
            ("起床の遅れ", &self.wake),
            ("入力 → Present の前", &self.in_to_begin),
            ("入力 → Present の後", &self.in_to_end),
            ("Present の長さ", &self.present),
            ("周期 ÷ µs", &self.cycles_per_us),
            ("1 フレームのスレッドの周期", &self.frame_cycles),
            ("b-hybrid の余裕", &self.margins),
            ("寝過ごし", &self.oversleeps),
        ]
        .into_iter()
        .filter(|(_, s)| s.is_thinned())
        .map(|(name, s)| (name, s.stride, s.samples.len(), s.n))
        .collect()
    }

    #[cfg(test)]
    pub(super) fn with_series_cap(mut self, cap: usize) -> Summarizer {
        for s in [
            &mut self.periods,
            &mut self.wake,
            &mut self.in_to_begin,
            &mut self.in_to_end,
            &mut self.present,
            &mut self.cycles_per_us,
            &mut self.frame_cycles,
            &mut self.margins,
            &mut self.oversleeps,
        ] {
            *s = Series::with_cap(cap);
        }
        self
    }

    fn hybrid_tally(&self) -> HybridTally {
        let rate = self.cycles_per_us.dist().map(|d| d.p50);
        let busy = match rate {
            Some(rate) if rate > 0 && self.fc_ticks > 0 && self.qpf > 0 => Some(
                self.fc_sum as f64 * self.qpf as f64
                    / (self.fc_ticks as f64 * 1_000_000.0 * rate as f64),
            ),
            _ => None,
        };
        HybridTally {
            margin: self.margins.dist(),
            oversleep: self.oversleeps.dist(),
            late_after_sleep: self.late_after_sleep,
            frame_cycles: self.frame_cycles.dist(),
            busy,
        }
    }

    pub fn finish(&self) -> Summary {
        let fps = match (self.first_begin, self.last_begin) {
            (Some((f0, t0)), Some((f1, t1))) if t1 > t0 && f1 > f0 && self.title.is_none() => {
                Some((f1 - f0) as f64 * self.qpf as f64 / (t1 - t0) as f64)
            }
            _ => None,
        };
        Summary {
            qpf: self.qpf,
            target_fps: self.fps,
            title: self.title.clone(),
            rows: self.rows,
            paced: self.paced,
            period: self.periods.dist(),
            long_periods: self.long_periods,
            gaps: self.gaps,
            wake_late: self.wake.dist(),
            late: self.late,
            rebased: self.rebased,
            skipped: self.skipped,
            sleeps: self.sleeps,
            head_calls: self.head_calls,
            input_to_present: self.in_to_begin.dist(),
            input_to_present_end: self.in_to_end.dist(),
            present_len: self.present.dist(),
            cycles_per_us: self.cycles_per_us.dist(),
            kinds: self.kinds,
            cpu_pairs: self.cpu_pairs,
            cpu_moved: self.cpu_moved,
            no_input: self.no_input,
            fps,
            glide: self.glide,
            hybrid: self.hybrid_tally(),
            thinned: self.thinned(),
        }
    }
}

/// 1つ前の行とのPresentの間隔とフレームの番号が飛んだかどうか。飛んだときは間隔を出さない。
fn period_from(prev: Option<&FrameRow>, r: &FrameRow) -> (Option<i64>, bool) {
    match prev {
        Some(p) if p.frame.wrapping_add(1) != r.frame => (None, true),
        Some(p) if p.present_begin != 0 && r.present_begin != 0 => {
            (Some(diff(r.present_begin, p.present_begin)), false)
        }
        _ => (None, false),
    }
}

impl Summary {
    pub fn lines(&self) -> Vec<String> {
        let q = self.qpf;
        let dist = |d: &Option<Dist>| match d {
            Some(d) => d.text(q),
            None => "n = 0（測れていない）".to_string(),
        };
        let head = match &self.title {
            None => "ペースの集計".to_string(),
            Some(t) => format!("ペースの集計 [{t}]"),
        };
        let mut v = vec![format!(
            "{head}: フレーム {} 件（うち B で先頭を決めた {} 件）、QPF {} Hz、ペース {} fps、番号の飛び {} 所",
            self.rows, self.paced, q, self.target_fps, self.gaps
        )];
        v.push(format!(
            "  周期（Present の前の間隔）: {}",
            dist(&self.period)
        ));
        v.push(format!(
            "  1.5 周期より長い周期: {} 件（周期 {} 件のうち）",
            self.long_periods,
            self.period.map_or(0, |d| d.n)
        ));
        if self.title.is_none() {
            v.push(match self.fps {
                Some(f) => format!("  最初と最後の Present から出した fps: {f:.4}"),
                None => "  fps: 出せない（Present が 2 件未満）".to_string(),
            });
        }
        if self.paced > 0 {
            v.push(format!(
                "  起床の遅れ（始めた時刻 − 期限）: {}",
                dist(&self.wake_late)
            ));
            v.push(format!(
                "  遅れて先頭へ来た: {} 件（B の {} 件のうち）、飛ばした格子点 {}、基点の置き直し {} 件、寝た回数 {}、先頭へ来た回数 {}",
                self.late, self.paced, self.skipped, self.rebased, self.sleeps, self.head_calls
            ));
        }
        v.push(format!(
            "  入力 → Present の前: {}",
            dist(&self.input_to_present)
        ));
        v.push(format!(
            "  入力 → Present の後: {}",
            dist(&self.input_to_present_end)
        ));
        v.push(format!(
            "  入力の地点を通らなかったフレーム: {} 件（{} 件のうち）",
            self.no_input, self.rows
        ));
        v.push(format!("  Present の長さ: {}", dist(&self.present_len)));
        v.push(format!(
            "  入力 → Present の前の周期 ÷ µs（QueryThreadCycleTime。ずっと CPU に載っていれば数える速さに近く、載っていない時間の割合だけ小さい）: {}",
            match &self.cycles_per_us {
                Some(d) => d.text_plain("周期/µs"),
                None => "n = 0（測れていない）".to_string(),
            }
        ));
        // 記録のない古いCSVと寝ない実行では行を出さない（0件とも書かない）。
        let h = &self.hybrid;
        if let Some(d) = &h.frame_cycles {
            v.push(format!(
                "  1 フレームのスレッドの周期（Present の前どうしの QueryThreadCycleTime の差。寝ていた間は数えない）: {}、使用率の見込み {}",
                d.text_plain("周期"),
                match h.busy {
                    Some(b) => format!(
                        "{:.1}%（論理コア 1 つを 100%。周期の和 ÷（その周期の時間 × 入力 → Present の前の周期 ÷ µs の中央値。見積もり））",
                        b * 100.0
                    ),
                    None => "出せない（周期 ÷ µs が無い）".to_string(),
                }
            ));
        }
        if let Some(d) = &h.oversleep {
            v.push(format!(
                "  寝過ごし（b-hybrid の先頭が待機タイマーで寝た枠の、1 枠の中の最大）: {}。寝た枠のうち遅れて先頭へ来た {} 件（寝た枠 {} 件のうち）",
                d.text_plain("µs"),
                h.late_after_sleep,
                d.n
            ));
        }
        if let Some(d) = &h.margin {
            v.push(format!(
                "  b-hybrid の余裕（1 枠の中の最大）: {}",
                d.text_plain("µs")
            ));
        }
        let kinds: Vec<String> = CORE_KINDS
            .iter()
            .map(|k| format!("{} {}", k.name(), self.kinds[k.index()]))
            .collect();
        v.push(format!(
            "  コアの種類（入力と Present の前の論理 CPU の効率クラス）: {}（{} 件のうち）",
            kinds.join(" / "),
            self.rows
        ));
        v.push(format!(
            "  入力と Present の前で論理 CPU が違った: {} 件（両方が取れた {} 件のうち）",
            self.cpu_moved, self.cpu_pairs
        ));
        let g = &self.glide;
        if g.nonzero > 0 {
            let ms = |ticks: i128| ticks as f64 * 1_000.0 / q.max(1) as f64;
            v.push(format!(
                "  格子の寄せ（枠の先頭が読んだ要求。正 = 伸ばす）: 要求が 0 でなかった枠 {} 件（{} 件のうち）・|要求| {GLIDE_COUNT_PPM} ppm 以上 {} 件・既定の上限 {} ppm 以上 {} 件・|要求| の最大 {} ppm・動かさなかった要求 {} 件・動かした量の絶対値の合計 {:.1} ms・正味 {:+.1} ms",
                g.nonzero,
                self.rows,
                g.counted,
                crate::rollback::GlideParams::DEFAULT.max_ppm,
                g.at_cap,
                g.max_abs_ppm,
                g.unapplied,
                ms(i128::from(g.moved_abs)),
                ms(i128::from(g.moved_net)),
            ));
        }
        if !self.thinned.is_empty() {
            let cols: Vec<String> = self
                .thinned
                .iter()
                .map(|(name, stride, kept, n)| {
                    format!("{name} {stride} 件に 1 件（標本 {kept} 件 / 全 {n} 件）")
                })
                .collect();
            v.push(format!(
                "  分位数は近似: 列が上限 {SERIES_CAP} 件を越えたので、走りの全体から等間隔に残した標本で p50 / p95 / p99 を出した（{}）。件数・最小・最大・平均・長い周期の数は全件で正確",
                cols.join("、")
            ));
        }
        v
    }
}

/// `Splitter`の結果。
#[derive(Debug, Clone)]
pub struct Report {
    pub all: Summary,
    pub by_phase: Vec<(Phase, Summary)>,
    pub by_core: Vec<(Phase, CoreKind, Summary)>,
}

impl Report {
    /// 本ログと`pacing_sum`に書く行。進め方ごとの集計は2つ以上の進め方が出たときだけ書く。コアの種類ごとの集計は種類が分かったフレームがあるときだけ書く。
    pub fn lines(&self) -> Vec<String> {
        let mut v = self.all.lines();
        if self.by_phase.len() > 1 {
            for (_, s) in &self.by_phase {
                v.extend(s.lines());
            }
        }
        if self.by_core.iter().any(|(_, k, _)| *k != CoreKind::Unknown) {
            for (_, _, s) in &self.by_core {
                v.extend(s.lines());
            }
        }
        v
    }

    pub fn phase(&self, p: Phase) -> Option<&Summary> {
        self.by_phase.iter().find(|x| x.0 == p).map(|x| &x.1)
    }

    pub fn core(&self, p: Phase, k: CoreKind) -> Option<&Summary> {
        self.by_core
            .iter()
            .find(|x| x.0 == p && x.1 == k)
            .map(|x| &x.2)
    }
}

/// 行を受け取り、全体・進め方ごと・（進め方、コアの種類）ごとに集計する。
/// 分けた集計でもPresentの間隔は進め方を問わず1つ前の行との差にする。同じ進め方の行どうしで差を取ると区間の境目をまたいだ数十秒の間隔ができてしまう。
#[derive(Debug, Clone)]
pub struct Splitter {
    qpf: u64,
    fps: u64,
    classes: Vec<u8>,
    /// 進め方の記録がない行をどれに数えるか。`None`なら全体の集計にだけ入れる。
    default_phase: Option<Phase>,
    all: Summarizer,
    phases: Vec<(Phase, Summarizer)>,
    cores: Vec<(Phase, CoreKind, Summarizer)>,
    prev: Option<FrameRow>,
}

impl Splitter {
    pub fn new(qpf: u64, fps: u64, classes: &[u8], default_phase: Option<Phase>) -> Splitter {
        Splitter {
            qpf,
            fps,
            classes: classes.to_vec(),
            default_phase,
            all: Summarizer::new(qpf, fps).with_classes(classes),
            phases: Vec::new(),
            cores: Vec::new(),
            prev: None,
        }
    }

    pub fn push(&mut self, r: &FrameRow) {
        self.all.push(r);
        let (period, gap) = period_from(self.prev.as_ref(), r);
        let fc = r.frame_cycles(self.prev.as_ref());
        self.prev = Some(*r);
        let Some(phase) = r.phase.or(self.default_phase) else {
            return;
        };
        let kind = core_kind(r.input_eff, r.present_eff, &self.classes);
        let (qpf, fps, classes) = (self.qpf, self.fps, &self.classes);
        let i = match self.phases.iter().position(|x| x.0 == phase) {
            Some(i) => i,
            None => {
                self.phases.push((
                    phase,
                    Summarizer::new(qpf, fps)
                        .with_classes(classes)
                        .titled(phase.name().to_string()),
                ));
                self.phases.len() - 1
            }
        };
        self.phases[i].1.add(r, period, gap, fc);
        let j = match self.cores.iter().position(|x| x.0 == phase && x.1 == kind) {
            Some(j) => j,
            None => {
                self.cores.push((
                    phase,
                    kind,
                    Summarizer::new(qpf, fps)
                        .with_classes(classes)
                        .titled(format!("{} / {}", phase.name(), kind.name())),
                ));
                self.cores.len() - 1
            }
        };
        self.cores[j].2.add(r, period, gap, fc);
    }

    pub fn finish(&self) -> Report {
        let mut by_phase: Vec<(Phase, Summary)> =
            self.phases.iter().map(|(p, s)| (*p, s.finish())).collect();
        by_phase.sort_by_key(|x| x.0);
        let mut by_core: Vec<(Phase, CoreKind, Summary)> = self
            .cores
            .iter()
            .map(|(p, k, s)| (*p, *k, s.finish()))
            .collect();
        by_core.sort_by_key(|x| (x.0, x.1));
        Report {
            all: self.all.finish(),
            by_phase,
            by_core,
        }
    }
}
