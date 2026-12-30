//! ローダーがゲームの起動とDLLの注入に使うWin32の呼び出し（`Win32`トレイト）。
//! 本番と自己検査では本物（`real::RealWin32`）を使う。
//! `cargo test`では好きな地点で失敗する偽物に差し替え、本物のプロセスを作らずに後始末を調べる。
//! ハンドルと相手のアドレスは生のポインタではなく数値で持つ。

use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Handle(pub usize);

/// 相手のプロセスの中のアドレス。こちらでは読めない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Remote(pub usize);

pub type ErrorCode = u32;

/// `process`と`thread`は呼んだ側が閉じる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessInfo {
    pub process: Handle,
    pub thread: Handle,
    pub pid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitResult {
    Signaled,
    TimedOut,
    Failed(ErrorCode),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawn {
    pub exe: PathBuf,
    /// 花映塚には何も渡さない。自己検査のターゲットにだけ渡す。
    pub args: Vec<OsString>,
    /// 作業フォルダ。花映塚はファイルを作業フォルダ基準で読むので、ゲームのフォルダにする。
    pub cwd: PathBuf,
    /// 足すか置き換える環境変数。空なら親の環境をそのまま継がせる（lpEnvironment = NULL）。
    pub env: Vec<(OsString, OsString)>,
    /// 最初のウィンドウを前面に出さずに起動するかどうか（`real::startup_info`）。
    pub no_activate: bool,
}

/// 起動の途中で画面とログに知らせたいイベント。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchNote {
    /// DLLの読み込みが最初の待ち時間で終わらなかった。ゲームのプロセスは生きているので待ち時間を延ばす。
    SlowLoad,
}

/// どれも結果を返すだけ。失敗の後始末は呼んだ側（`launch.rs`）が決める。
pub trait Win32 {
    fn read_file(&mut self, path: &Path) -> Result<Vec<u8>, String>;

    /// `LoadLibraryW`のアドレス。リモートスレッドの入口にそのまま使える。
    /// kernel32.dllはOSを起動し直すまでどのプロセスでも同じアドレスにあるため。
    fn load_library_w_address(&mut self) -> Result<usize, ErrorCode>;

    fn create_process_suspended(&mut self, spawn: &Spawn) -> Result<ProcessInfo, ErrorCode>;

    fn virtual_alloc(&mut self, process: Handle, size: usize) -> Result<Remote, ErrorCode>;

    /// 全部書き込めなかったら失敗。
    fn write_memory(&mut self, process: Handle, at: Remote, data: &[u8]) -> Result<(), ErrorCode>;

    /// 全部読み取れなかったら失敗。
    fn read_memory(&mut self, process: Handle, at: usize, len: usize)
    -> Result<Vec<u8>, ErrorCode>;

    /// ゲームのコードを書き換える。保護を書き込み可能にして書き、保護を戻して`FlushInstructionCache`を呼ぶ。
    /// 書く前の照合と書いた後の読み直しは呼んだ側がする。
    fn patch_code(&mut self, process: Handle, at: usize, data: &[u8]) -> Result<(), ErrorCode>;

    /// 返したハンドルは呼んだ側が閉じる。
    fn create_remote_thread(
        &mut self,
        process: Handle,
        start: usize,
        param: Remote,
    ) -> Result<Handle, ErrorCode>;

    fn wait(&mut self, handle: Handle, timeout_ms: u32) -> WaitResult;

    /// スレッドの終了コード。`LoadLibraryW`の戻り値（読み込んだDLLのアドレス。0 = 失敗）が入っている。
    fn thread_exit_code(&mut self, thread: Handle) -> Result<u32, ErrorCode>;

    fn virtual_free(&mut self, process: Handle, at: Remote) -> Result<(), ErrorCode>;

    /// 戻り値は呼ぶ前の停止の回数。
    fn resume_thread(&mut self, thread: Handle) -> Result<u32, ErrorCode>;

    fn terminate_process(&mut self, process: Handle, exit_code: u32) -> Result<(), ErrorCode>;

    /// 失敗しても呼んだ側にできることはない。
    fn close_handle(&mut self, handle: Handle) -> Result<(), ErrorCode>;

    /// 知らせを画面とログに出す。出さない実装では何もしない。
    fn note(&mut self, _note: LaunchNote) {}
}
